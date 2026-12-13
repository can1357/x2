//! A JS class's constructor and instance prototype are views of its Python type. The
//! members stay in the type's namespace (its MRO) so normal descriptors, instance storage,
//! `super` and version-guarded method loads keep working; the views add the JS property
//! model on top: attributes, key order, accessors, deletion and extensibility.
//!
//! **Prototype members** live in the namespace. A class body's methods (JS functions) and
//! accessors (`property`) are implicit members with the default attributes (methods
//! writable and configurable, accessors configurable, neither enumerable), behind a virtual
//! `constructor`. The first change through the view materializes [`PROTO_KEYS`]: every own
//! key in order with its attribute bits, from then on the authority for membership and
//! order. The namespace value encodes what Python instance lookup must do: a writable data
//! value as itself (a JS function that takes no `this` in a `staticmethod`), a
//! non-writable one in a [`ReadOnly`] data descriptor that refuses instance stores, an
//! accessor as `property(get, set)`, or as a [`LateAccessor`] when it arrives after
//! instances may already hold an own value of its name, which must keep shadowing it (both
//! wrappers defer to such an own value). Every namespace change bumps the type's version, so
//! the caches and traces that loaded a member through Python's protocol (method loads,
//! shape guards) miss once it is redefined as an accessor, made non-writable or deleted.
//!
//! **Constructor members** (statics) are listed in [`STATIC_KEYS`] after `length`, `name`
//! and `prototype`. A static's value is in [`STATIC_VALUES`] (accessors, functions,
//! `length`/`name` overrides, and anything whose namespace slot a prototype member holds),
//! else in the namespace: a class body's static methods keep their `classmethod` or
//! `staticmethod` there and plain data stays itself, so Python `super` lookups see them. A
//! class body collects its statics in a dict of its own and returns it, and [`mark_class`]
//! distributes them; a static and an instance member may share a key.
//!
//! Builtin JS types register a layout with [`install_builtin`]: their tables are complete
//! from the start, and their prototype is the view or a separate JS dict.

use abi::{RootSlots, Value, rooted};
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::slots::Change;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute, attrs,
    call, descr, instance, intern, mro, native, slots, typeops,
};
use objects::typeobj::MethodKind;

use super::properties::{self, ACCESSOR, CONFIGURABLE, Descriptor, Outcome, Property, WRITABLE};
use super::{
    JS_FUNCTION_PROTO_KEY, JS_OBJECT_PROTO_KEY, TypeKey, binds_receiver, call_this, int_value, is_js_object,
    ops_helpers, registered, state_rt, str_is, symbols, type_error, type_namespace,
};
use crate::function::Function;
use crate::state::VmThread;

static PROTOTYPE_TYPE: TypeKey = TypeKey::new("JsClassPrototype");
static READ_ONLY_TYPE: TypeKey = TypeKey::new("JsReadOnlyMember");
static LATE_ACCESSOR_TYPE: TypeKey = TypeKey::new("JsLateAccessor");

/// The prototype view's fields. Every one is created on first need.
/// Prototype own keys in order → attribute bits; absent while the members are implicit.
const PROTO_KEYS: u32 = 0;
/// Constructor own keys in order → attribute bits; absent: `length`, `name`, `prototype`.
const STATIC_KEYS: u32 = 1;
/// Static values kept outside the namespace (accessors as `property` objects).
const STATIC_VALUES: u32 = 2;
/// Accessor functions materialized for a builtin's native getters, as `property` objects.
const ACCESSORS: u32 = 3;
/// [`PROTO_SEALED`], [`CTOR_SEALED`] and [`PROTO_REPARENTED`].
const STATE: u32 = 4;
/// The prototype's `[[Prototype]]` that `Object.setPrototypeOf` gave it (`None` for
/// `null`); meaningful under [`PROTO_REPARENTED`].
const PARENT: u32 = 5;
/// The constructor's `[[Prototype]]` that `Object.setPrototypeOf` gave it (`None` for
/// `null`); meaningful under [`CTOR_REPARENTED`].
const CTOR_PARENT: u32 = 6;
const FIELDS: u16 = 7;

/// [`STATE`] bit: the prototype is not extensible.
const PROTO_SEALED: i64 = 1;
/// [`STATE`] bit: the constructor is not extensible.
const CTOR_SEALED: i64 = 2;
/// [`STATE`] bit: the prototype's `[[Prototype]]` is [`PARENT`] rather than its base
/// class's prototype.
const PROTO_REPARENTED: i64 = 4;
/// Some ordinary instance of this exact class has used JS descriptor attributes.
const INSTANCE_DESCRIPTORS: i64 = 8;
/// [`STATE`] bit: the class stands for instances of its base whose `[[Prototype]]`
/// `Object.setPrototypeOf` set to [`PARENT`] ([`set_instance_prototype`]). It declares no
/// member, its prototype view has no own property (not even `constructor`) and is never
/// exposed: `[[GetPrototypeOf]]` of its instances answers [`PARENT`].
const INSTANCE_PROTO: i64 = 16;
/// [`STATE`] bit: the constructor's `[[Prototype]]` is [`CTOR_PARENT`] rather than its
/// base class.
const CTOR_REPARENTED: i64 = 32;

/// The classes [`set_instance_prototype`] made, as `(base, prototype, class)` triples in a
/// flat list, most recent last, so that instances given the same prototype share one.
static INSTANCE_PROTO_CLASSES: super::StateKey = super::StateKey::new("js.instance_proto_classes");
/// Most triples [`INSTANCE_PROTO_CLASSES`] keeps.
const INSTANCE_PROTO_CACHE: usize = 64;

/// An ordinary JS class instance using the instance field/dict layout.
pub fn ordinary_instance(rt: &Rt, obj: Value) -> bool {
    Gc::<instance::Instance>::downcast(obj).is_some() && is_js_class(rt.type_of(obj))
}

/// Materialized own fields of a plain JS class whose Python `__dict__` read is the
/// ordinary built-in getter (not a host exotic or an override). Guard the class version
/// and reload the dict field on each hit: assigning another instance's dict is legal.
pub fn reflected_instance_storage(rt: &Rt, object: Value) -> Option<Gc<Dict>> {
    if !ordinary_instance(rt, object) { return None; }
    let class = rt.type_of(object);
    let map = attrs::existing_dict(rt, object)?;
    if !map.value(rt).is_dict() || dict::metadata(map).is_some()
        || !dict::has_only_exact_str_keys(&map)
        || !attribute::uses_generic_getattribute(rt, class)
        || !mro::mro_types(class).all(|base| is_js_class(base) || base == rt.ty(BuiltinType::Object))
    {
        return None;
    }
    let getter = mro::lookup_name(rt, class, Name::Dict).and_then(descr::native_def)?;
    core::ptr::eq(getter, &objects::typeops::SUBTYPE_DICT).then_some(map)
}

/// Whether `obj` is an instance of a JS class extending a builtin with a native payload
/// (`Map`, `Date`, `String` …), whose own properties live in the instance storage that
/// builtin lays out, with no Python `__dict__` attribute (and a `String` object's indices
/// beside it): their own keys come from the JS internal methods.
pub(super) fn extends_builtin(rt: &Rt, obj: Value) -> bool {
    ordinary_instance(rt, obj)
        && !mro::mro_types(rt.type_of(obj)).all(|base| is_js_class(base) || base == rt.ty(BuiltinType::Object))
}

/// These receivers cannot use a type-only Python attribute cache: an own JS getter
/// or read-only field can shadow the raw value in the instance dictionary.
pub fn uses_instance_descriptors(rt: &Rt, obj: Value) -> bool {
    // Only an ordinary instance's class gets the bit (`materialize_instance`).
    Gc::<instance::Instance>::downcast(obj).is_some() && state_bits(rt, rt.type_of(obj)) & INSTANCE_DESCRIPTORS != 0
}

pub(super) fn descriptor_storage(rt: &Rt, obj: Value) -> Option<Gc<Dict>> {
    if !uses_instance_descriptors(rt, obj) { return None; }
    attrs::existing_dict(rt, obj).filter(|&dict| dict::metadata(dict).is_some())
}

fn materialize_instance(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Dict>>> {
    if !ordinary_instance(rt, obj) { return Ok(None); }
    let class = rt.type_of(obj);
    if state_bits(rt, class) & INSTANCE_DESCRIPTORS == 0 {
        set_state_bit(rt, class, INSTANCE_DESCRIPTORS)?;
        slots::type_modified(rt, class, Change::Attribute)?;
    }
    attrs::instance_dict(rt, obj)
}

const METHOD: u32 = WRITABLE | CONFIGURABLE;
const GETTER: u32 = ACCESSOR | CONFIGURABLE;
/// A function's `length` and `name`: non-writable, non-enumerable, configurable.
const HIDDEN_CONSTANT: u32 = CONFIGURABLE;
/// A class's `prototype`: non-writable, non-enumerable, non-configurable.
const FROZEN: u32 = 0;
const READ_ONLY_MESSAGE: &str = "Attempted to assign to readonly property.";

struct Prototype(Value);

// SAFETY: the owner is the native payload's only reference and is immutable after allocation.
unsafe impl native::NativeObject for Prototype {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.0);
    }
}

/// A non-writable prototype data member in the namespace: instance stores refuse unless
/// the instance has its own property of that name, which also shadows it.
struct ReadOnly {
    value: Value,
    key: Value,
}

// SAFETY: both values are immutable after allocation and reported here.
unsafe impl native::NativeObject for ReadOnly {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.value);
        tracer.value(self.key);
    }
}

static READ_ONLY_METHODS: &[MethodDef] = &[
    MethodDef::method("__get__", NativeFn::Positional { min: 1, max: 2, f: read_only_get }),
    MethodDef::method("__set__", NativeFn::Positional { min: 2, max: 2, f: read_only_set }),
    MethodDef::method("__delete__", NativeFn::OneArg(read_only_delete)),
];

fn read_only(value: Value) -> Option<&'static ReadOnly> {
    native::get::<ReadOnly>(&value).map(|data| {
        // SAFETY: the payload lives as long as its object, which the caller holds.
        unsafe { &*core::ptr::from_ref(data) }
    })
}

fn read_only_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let data = read_only(this).expect("a read-only member");
    let instance = args[0];
    if instance.is_none() {
        return Ok(data.value);
    }
    if let Some(own) = attrs::instance_attribute(rt, instance, data.key)? {
        return Ok(own);
    }
    if binds_receiver(data.value) && slots::is_descriptor(rt, data.value) {
        let owner = rt.type_of(instance).value(rt);
        return slots::descr_get(rt, data.value, Some(instance), owner);
    }
    Ok(data.value)
}

fn read_only_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let data = read_only(this).expect("a read-only member");
    let (instance, value) = (args[0], args[1]);
    if attrs::instance_attribute(rt, instance, data.key)?.is_some()
        && let Some(storage) = attrs::instance_dict(rt, instance)?
    {
        dict::setitem(rt, storage, data.key, value)?;
        return Ok(Value::NONE);
    }
    Err(type_error(rt, READ_ONLY_MESSAGE))
}

fn read_only_delete(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    let data = read_only(this).expect("a read-only member");
    if attrs::instance_attribute(rt, instance, data.key)?.is_some()
        && let Some(storage) = attrs::instance_dict(rt, instance)?
    {
        dict::delitem(rt, storage, data.key)?;
    }
    Ok(Value::NONE)
}

/// A prototype accessor installed while instances of the class (or of a subclass) may
/// already hold an own value of its name ([`instances_may_hold_own`]). Python's attribute
/// protocol lets a data descriptor beat the instance's storage, as a `property` would; this
/// one defers to an own value for reads, stores and deletes, as JS's own-first lookup does,
/// and otherwise runs the JS halves with the instance as `this`.
struct LateAccessor {
    getter: Value,
    setter: Value,
    key: Value,
}

// SAFETY: the values are immutable after allocation and reported here.
unsafe impl native::NativeObject for LateAccessor {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.getter);
        tracer.value(self.setter);
        tracer.value(self.key);
    }
}

static LATE_ACCESSOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__get__", NativeFn::Positional { min: 1, max: 2, f: late_accessor_get }),
    MethodDef::method("__set__", NativeFn::Positional { min: 2, max: 2, f: late_accessor_set }),
    MethodDef::method("__delete__", NativeFn::OneArg(late_accessor_delete)),
];

fn late_accessor(value: Value) -> Option<&'static LateAccessor> {
    native::get::<LateAccessor>(&value).map(|data| {
        // SAFETY: the payload lives as long as its object, which the caller holds.
        unsafe { &*core::ptr::from_ref(data) }
    })
}

fn late_accessor_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let data = late_accessor(this).expect("a late accessor");
    let instance = args[0];
    if instance.is_none() {
        return Ok(this);
    }
    if let Some(own) = attrs::instance_attribute(rt, instance, data.key)? {
        return Ok(own);
    }
    if data.getter.is_undefined() {
        return Ok(Value::UNDEFINED);
    }
    call_this(rt, data.getter, instance, &[])
}

fn late_accessor_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let data = late_accessor(this).expect("a late accessor");
    let (instance, value) = (args[0], args[1]);
    if attrs::instance_attribute(rt, instance, data.key)?.is_some()
        && let Some(storage) = attrs::instance_dict(rt, instance)?
    {
        dict::setitem(rt, storage, data.key, value)?;
        return Ok(Value::NONE);
    }
    if data.setter.is_undefined() {
        return Err(type_error(rt, READ_ONLY_MESSAGE));
    }
    call_this(rt, data.setter, instance, &[value])?;
    Ok(Value::NONE)
}

fn late_accessor_delete(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    let data = late_accessor(this).expect("a late accessor");
    if attrs::instance_attribute(rt, instance, data.key)?.is_some()
        && let Some(storage) = attrs::instance_dict(rt, instance)?
    {
        dict::delitem(rt, storage, data.key)?;
    }
    Ok(Value::NONE)
}

/// Whether an instance of `class` or of one of its subclasses may hold an own value in its
/// storage: one stored an attribute (its class has shared keys) or took a descriptor table.
/// A class nothing has instantiated yet answers false, so a prototype patched before use
/// keeps a plain `property`.
fn instances_may_hold_own(rt: &Rt, class: Gc<Type>) -> bool {
    objects::subclasses::any_in_hierarchy(rt, class, &mut |ty| {
        Gc::<Dict>::downcast(ty.shared_keys.get()).is_some_and(|keys| dict::len(keys) != 0)
            || state_bits(rt, ty) & INSTANCE_DESCRIPTORS != 0
    })
}

/// Whether `member`, found on an ordinary instance's class, is one a JS class body or
/// prototype view put there (a method, a plain value, an accessor, a read-only member)
/// rather than a native data descriptor with storage of its own.
fn js_member(rt: &Rt, member: Value) -> bool {
    !slots::is_data_descriptor(rt, member)
        || rt.is_exact(member, BuiltinType::Property)
        || read_only(member).is_some()
        || late_accessor(member).is_some()
}

fn owner(value: Value) -> Option<Gc<Type>> {
    Gc::<Type>::downcast(native::get::<Prototype>(&value)?.0)
}

/// The class whose prototype view `value` is, if it is one.
pub(crate) fn view_owner(value: Value) -> Option<Gc<Type>> {
    owner(value)
}

/// Whether `ty` has the JS views: a JS class or a builtin registered with a layout.
pub(crate) fn has_view(ty: Gc<Type>) -> bool {
    !ty.js_prototype.get().is_unbound()
}

/// Whether `ty` is a class a JS class body created (or one of its subclasses).
pub(crate) fn is_js_class(ty: Gc<Type>) -> bool {
    has_view(ty) && ty.has_flags(TypeFlags::HEAP_TYPE)
}

/// JS property operations on these receivers are not ordinary Python attribute operations.
pub fn uses_class_prototype_protocol(_rt: &Rt, value: Value) -> bool {
    Gc::<Type>::downcast(value).is_some_and(has_view) || owner(value).is_some()
}

/// The storage of a constructor's own JS data property, pinned by the constructor version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassStatic {
    /// A plain slot, including a receiver-aware native class method descriptor.
    Value(Value),
    /// A Python classmethod/staticmethod; `__init__` can replace its callable in place.
    Wrapper(Value),
}

/// A non-allocating proof of `static_own` for named data properties. Never unwrap a
/// descriptor that would bind or call guest code; leave those to the property protocol.
pub fn class_static(rt: &Rt, object: Value, name: Gc<Str>) -> Option<ClassStatic> {
    let class = Gc::<Type>::downcast(object)?;
    let key = name.value(rt);
    if class.ty() != rt.ty(BuiltinType::Type)
        || !has_view(class)
        || class.version.get() == 0
        || string::cached_hash(name).is_none()
        || is_reserved(key)
        || mro::lookup(class.ty(), name).is_some()
    {
        return None;
    }
    // Without a static table only reserved properties are own. A namespace wrapper
    // alone may instead be shadowed by an inherited JS static.
    let flags = flags_of(dict::lookup_fast(rt, static_keys(rt, class)?, key)??)?;
    if flags & ACCESSOR != 0
        || is_constructor_key(key) && proto_keys(rt, class).is_none()
    {
        return None;
    }
    if let Some(values) = static_values(rt, class)
        && let Some(value) = dict::lookup_fast(rt, values, key)?
    {
        return Some(ClassStatic::Value(value));
    }
    if let Some(keys) = proto_keys(rt, class)
        && !private_key(key)
        && dict::find_fast(rt, keys, key)?.is_some()
    {
        return None;
    }
    let raw = dict::lookup_fast(rt, type_namespace(class), key)??;
    if proto_keys(rt, class).is_none() && implicit_flags(rt, key, raw).is_some() {
        return None;
    }
    if rt.is_exact(raw, BuiltinType::StaticMethod) || rt.is_exact(raw, BuiltinType::ClassMethod) {
        return (!instance::field(rt, raw, descr::WRAPPED_CALLABLE_FIELD).is_unbound())
            .then_some(ClassStatic::Wrapper(raw));
    }
    if rt.is_exact(raw, BuiltinType::ClassMethodDescriptor) && !super::native_takes_this(raw) {
        return None;
    }
    Some(ClassStatic::Value(raw))
}

/// The accessor object of a constructor's own JS accessor property, under [`class_static`]'s
/// proof and pinned the same way by the constructor version. Its getter is read on each
/// use ([`accessor_getter`]).
pub fn class_static_accessor(rt: &Rt, object: Value, name: Gc<Str>) -> Option<Value> {
    let class = Gc::<Type>::downcast(object)?;
    let key = name.value(rt);
    if class.ty() != rt.ty(BuiltinType::Type)
        || !has_view(class)
        || class.version.get() == 0
        || string::cached_hash(name).is_none()
        || is_reserved(key)
        || mro::lookup(class.ty(), name).is_some()
    {
        return None;
    }
    let flags = flags_of(dict::lookup_fast(rt, static_keys(rt, class)?, key)??)?;
    if flags & ACCESSOR == 0 || is_constructor_key(key) && proto_keys(rt, class).is_none() {
        return None;
    }
    dict::lookup_fast(rt, static_values(rt, class)?, key)?
}

/// The function `[[Get]]` calls for a class accessor object, `undefined` without a getter.
pub fn accessor_getter(accessor: Value) -> Value {
    halves(accessor).0
}

/// The live JS method of a Python `property` that can run as a one-argument getter frame.
pub(crate) fn getter_function(descriptor: Value) -> Option<Gc<Function>> {
    let function = super::function_props::js_function(descr::cached_getter(descriptor)?)?;
    (function.positional_arity() == 1 && function.code().has_flags(CodeFlags::METHOD)).then_some(function)
}

/// An ordinary class getter that JS reads directly. A getter's return value is not a
/// method to bind, and an exception from its body is not a missing property.
pub(crate) fn ordinary_getter(rt: &Rt, obj: Value, name: Gc<Str>) -> Option<(Value, Gc<Function>)> {
    if !ordinary_instance(rt, obj) { return None; }
    let class = rt.type_of(obj);
    let descriptor = mro::lookup_cached(rt, class, name)?;
    if !rt.is_exact(descriptor, BuiltinType::Property)
        || class.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) || class.has_flags(TypeFlags::HAS_GETATTR)
        || !ops_helpers::uses_python_methods(rt, obj)
        || super::is_js_instance(rt, obj, &super::globals::JS_STRING_CTOR)
    {
        return None;
    }
    Some((descriptor, getter_function(descriptor)?))
}

/// Marks a class a JS class body created, and distributes its static members.
///
/// `body` (`crates/ts` `class_body`) carries a statics dict, a computed instance field
/// count, or a pair when both are present. Neither can collide with a JS member name.
pub(crate) fn mark_class(rt: &mut Rt, ty: Gc<Type>, body: Value) -> PyResult<()> {
    // A custom metaclass can return a class that already has its own prototype.
    if has_view(ty) || !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return Ok(());
    }
    ty.js_prototype.set(rt, ty, Value::NONE);
    super::native_expando::enroll_subclass(ty);
    let (statics, computed) = match Gc::<Tuple>::exact(body) {
        Some(pair) if let &[statics, computed] = tuple::as_slice(&pair) => (statics, computed),
        _ => (body, body),
    };
    if computed.is_int() {
        ty.js_computed_fields.set(computed.as_int().clamp(0, i64::from(u8::MAX)) as u8);
    }
    let Some(statics) = Gc::<Dict>::exact(statics) else { return Ok(()) };
    let namespace = type_namespace(ty);
    rooted(rt, 3, |rt, roots| {
        roots.set(0, statics.value(rt));
        let table = materialize_statics(rt, ty)?;
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(statics, &mut cursor) {
            roots.set(1, key);
            if rt.is_exact(value, BuiltinType::Property) {
                let merged = match static_values(rt, ty).map(|values| dict::lookup(rt, values, key)).transpose()?.flatten() {
                    Some(old) if rt.is_exact(old, BuiltinType::Property) => {
                        let (old_get, old_set) = halves(old);
                        let (get, set) = halves(value);
                        let get = if get.is_undefined() { old_get } else { get };
                        let set = if set.is_undefined() { old_set } else { set };
                        new_accessor(rt, get, set)?
                    }
                    _ => value,
                };
                roots.set(2, merged);
                put_static_value(rt, ty, key, merged)?;
                dict::setitem(rt, table, key, flags_value(GETTER))?;
                continue;
            }
            dict::setitem(rt, table, key, flags_value(METHOD))?;
            if is_reserved(key) || proto_flags(rt, ty, key)?.is_some() {
                let function = descr::wrapped_callable(rt, value).unwrap_or(value);
                put_static_value(rt, ty, key, function)?;
            } else {
                dict::setitem(rt, namespace, key, value)?;
            }
        }
        slots::type_modified(rt, ty, Change::Attribute)
    })
}

/// A key of a builtin's own property, with its attribute bits.
pub(crate) struct Member {
    pub key: Key,
    pub flags: u32,
}

/// A string key, or a well-known symbol by its `Symbol.<name>`.
pub(crate) enum Key {
    Name(&'static str),
    Symbol(&'static str),
}

impl Member {
    /// A member with the attribute bits `flags`.
    pub const fn with(key: Key, flags: u32) -> Self {
        Self { key, flags }
    }
}

/// Gives the builtin JS type `ty` its views: the constructor named `name` with `length`,
/// whose own keys are `statics` in order, and when `prototype` is not empty a prototype
/// view whose own keys are those of `prototype` (else the namespace's `prototype` entry is
/// the prototype). A member the namespace lacks is skipped; an accessor member the
/// namespace holds as a plain value becomes a data property; `Symbol.species` gets its
/// standard getter.
pub(crate) fn install_builtin(
    rt: &mut Rt,
    ty: Gc<Type>,
    name: &str,
    length: i64,
    statics: &'static [Member],
    prototype: &'static [Member],
) -> PyResult<()> {
    slots::type_modified(rt, ty, Change::Attribute)?;
    let view = view_object(rt, ty)?;
    rooted(rt, 3, |rt, roots| {
        roots.set(0, view);
        let static_table = dict::new(rt)?;
        roots.set(1, static_table);
        let static_table = Gc::<Dict>::exact(static_table).expect("fresh dict");
        let length_key = super::name(rt, "length")?;
        put_static_value(rt, ty, length_key, int_value(length))?;
        let shown = super::new_str(rt, name)?;
        roots.set(2, shown);
        let name_key = super::name(rt, "name")?;
        put_static_value(rt, ty, name_key, shown)?;
        let namespace = type_namespace(ty);
        // An empty table: the prototype is the namespace's dict, with no implicit members.
        let table = dict::new(rt)?;
        instance::set_field(rt, view, PROTO_KEYS, table);
        let table = Gc::<Dict>::exact(table).expect("fresh dict");
        for member in prototype {
            let key = member_key(rt, &member.key)?;
            if key.is_unbound() {
                continue;
            }
            let mut flags = member.flags;
            match dict::lookup(rt, namespace, key)? {
                Some(value) if flags & ACCESSOR != 0
                    && !rt.is_exact(value, BuiltinType::Property)
                    && descr::getset_owner(value).is_none() =>
                {
                    flags = METHOD;
                }
                Some(_) => {}
                None if is_constructor_key(key) => {}
                None => continue,
            }
            dict::setitem(rt, table, key, flags_value(flags))?;
        }
        if !prototype.is_empty() {
            append_unlisted(rt, namespace, table, |rt, value| {
                if rt.is_exact(value, BuiltinType::Property) || descr::getset_owner(value).is_some() {
                    Some(GETTER)
                } else if rt.is_exact(value, BuiltinType::MethodDescriptor)
                    || Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
                {
                    Some(METHOD)
                } else {
                    None
                }
            })?;
        }
        instance::set_field(rt, view, STATIC_KEYS, static_table.value(rt));
        let species = symbols::species(rt);
        for member in statics {
            let key = member_key(rt, &member.key)?;
            if key.is_unbound() {
                continue;
            }
            if key == species && member.flags & ACCESSOR != 0 {
                let getter = descr::new_native_function(rt, &SPECIES_GET, Value::NONE)?;
                let property = rooted(rt, 1, |rt, roots| {
                    roots.set(0, getter);
                    new_accessor(rt, getter, Value::UNDEFINED)
                })?;
                put_static_value(rt, ty, key, property)?;
            } else if !(is_reserved(key) || namespace_static(rt, ty, key)?.is_some()) {
                continue;
            }
            dict::setitem(rt, static_table, key, flags_value(member.flags))?;
        }
        append_unlisted(rt, namespace, static_table, |rt, value| {
            (descr::wrapped_callable(rt, value).is_some() || rt.is_exact(value, BuiltinType::ClassMethodDescriptor))
                .then_some(METHOD)
        })?;
        Ok(())
    })
}

/// Appends to `table` the namespace members a layout does not list (x2's own extensions,
/// members added after the layout was written) that `kind` classifies, skipping Python
/// special names and the keys `table` already has.
fn append_unlisted(
    rt: &mut Rt,
    namespace: Gc<Dict>,
    table: Gc<Dict>,
    kind: impl Fn(&Rt, Value) -> Option<u32>,
) -> PyResult<()> {
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        if !is_key(rt, key) || is_python_name(key) || private_key(key) {
            continue;
        }
        let Some(flags) = kind(rt, value) else { continue };
        if dict::lookup(rt, table, key)?.is_none() {
            dict::setitem(rt, table, key, flags_value(flags))?;
        }
    }
    Ok(())
}

static SPECIES_GET: MethodDef =
    MethodDef::method("get [Symbol.species]", NativeFn::Positional { min: 1, max: 1, f: species_get })
        .with_js_receiver();

/// Only our own `get [Symbol.species]() { return this; }` is a side-effect-free
/// species Get. Don't call an arbitrary getter just to decide whether to call
/// the library algorithm, which would observe the property again.
pub(super) fn intrinsic_species_getter(rt: &mut Rt, class: Gc<Type>) -> PyResult<bool> {
    if !has_view(class) || class.ty() != rt.ty(BuiltinType::Type) { return Ok(false); }
    let key = symbols::species(rt);
    let prop = static_own(rt, class, key)?;
    Ok(prop.is_some_and(|p| p.accessor() && descr::native_def(p.getter())
        .is_some_and(|def| core::ptr::eq(def, &SPECIES_GET))))
}

/// Whether `class` inherits the native species getter immediately from `base`, without an own override.
pub(super) fn inherits_intrinsic_species(rt: &mut Rt, class: Gc<Type>, base: Gc<Type>) -> PyResult<bool> {
    let key = symbols::species(rt);
    Ok(has_view(class) && class.ty() == rt.ty(BuiltinType::Type)
        && constructor_parent(rt, class) == base.value(rt)
        && static_own(rt, class, key)?.is_none()
        && intrinsic_species_getter(rt, base)?)
}

/// `get [Symbol.species]() { return this; }`.
fn species_get(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(args[0])
}

/// Sets the constructor `class`'s own `prototype` value to `prototype` (a builtin whose
/// prototype is another type's view or dict).
/// The reserved `prototype` key cannot affect a cached static method.
pub(crate) fn set_builtin_prototype(rt: &mut Rt, class: Gc<Type>, prototype: Value) -> PyResult<()> {
    let key = super::name(rt, "prototype")?;
    put_static_value(rt, class, key, prototype)
}

/// The class whose prototype object `proto` is: a view's class, or the `constructor` of a
/// builtin's dict prototype.
pub(crate) fn class_of_prototype(rt: &mut Rt, proto: Value) -> PyResult<Option<Gc<Type>>> {
    if let Some(class) = owner(proto) {
        return Ok(Some(class));
    }
    let Some(storage) = Gc::<Dict>::downcast(proto) else { return Ok(None) };
    let key = super::name(rt, "constructor")?;
    let Some(class) = dict::lookup(rt, storage, key)?.and_then(Gc::<Type>::downcast) else { return Ok(None) };
    if !has_view(class) {
        return Ok(None);
    }
    Ok((prototype_object(rt, class)? == proto).then_some(class))
}

/// The prototype object of the builtin or class `class` (its view or its dict).
pub(crate) fn prototype_of_class(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    prototype_object(rt, class)
}

fn member_key(rt: &mut Rt, key: &Key) -> PyResult<Value> {
    match *key {
        Key::Name(text) => super::name(rt, text),
        Key::Symbol(text) => Ok(symbols::well_known(rt, text)),
    }
}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsClassPrototype",
            module: "js",
            doc: None,
            layout: native::layout(FIELDS),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&PROTOTYPE_TYPE, ty);
    let member = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsReadOnlyMember",
            module: "js",
            doc: Some("A non-writable member of a JS class prototype."),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: READ_ONLY_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&READ_ONLY_TYPE, member);
    let late = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsLateAccessor",
            module: "js",
            doc: Some("A JS class prototype accessor that defers to an instance's own value."),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: LATE_ACCESSOR_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&LATE_ACCESSOR_TYPE, late);
    Ok(())
}

/// The prototype view of `class` (the class's own state holder), created on first need.
fn view_object(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let existing = class.js_prototype.get();
    if existing.is_obj() {
        return Ok(existing);
    }
    let ty = registered(rt, &PROTOTYPE_TYPE)?;
    let owner = class.value(rt);
    let value = native::alloc(rt, ty, Prototype(owner))?;
    class.js_prototype.set(rt, class, value);
    Ok(value)
}

/// `class.prototype`: the namespace's `prototype` entry of a builtin with a dict prototype,
/// else the view.
fn prototype_object(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    if let Some(table) = proto_keys(rt, class)
        && dict::len(table) != 0
    {
        return view_object(rt, class);
    }
    let key = rt.name(Name::Prototype);
    if let Some(value) = static_values(rt, class).and_then(|values| dict::get_str(values, prototype_text(rt)))
    {
        return Ok(value);
    }
    if proto_flags(rt, class, key)?.is_none()
        && let Some(value) = dict::lookup(rt, type_namespace(class), key)?
    {
        return Ok(value);
    }
    view_object(rt, class)
}

fn prototype_text(rt: &Rt) -> Gc<Str> {
    Gc::<Str>::exact(rt.name(Name::Prototype)).expect("interned prototype name")
}

fn first_base(class: Gc<Type>) -> Option<Gc<Type>> {
    let bases = Gc::<Tuple>::downcast(class.bases.get())?;
    if tuple::len(bases) == 0 {
        return None;
    }
    Gc::<Type>::downcast(tuple::item(bases, 0))
}

fn ordinary_metatype_get(rt: &Rt, class: Gc<Type>) -> bool {
    let meta = class.ty();
    meta.slot(Slot::GetAttribute) == rt.ty(BuiltinType::Type).slot(Slot::GetAttribute)
        && meta.slot(Slot::GetAttr).is_none()
}

fn ordinary_metatype_store(rt: &Rt, class: Gc<Type>, key: Value, slot: Slot) -> bool {
    let meta = class.ty();
    meta.slot(slot) == rt.ty(BuiltinType::Type).slot(slot)
        && Gc::<Str>::exact(key).is_none_or(|text| {
            !mro::lookup_cached(rt, meta, text).is_some_and(|value| slots::is_data_descriptor(rt, value))
        })
}

fn field_dict(rt: &Rt, class: Gc<Type>, field: u32) -> Option<Gc<Dict>> {
    let view = class.js_prototype.get();
    if !view.is_obj() {
        return None;
    }
    Gc::<Dict>::exact(instance::field(rt, view, field))
}

fn field_dict_or_new(rt: &mut Rt, class: Gc<Type>, field: u32) -> PyResult<Gc<Dict>> {
    if let Some(existing) = field_dict(rt, class, field) {
        return Ok(existing);
    }
    let view = view_object(rt, class)?;
    let created = dict::new(rt)?;
    instance::set_field(rt, view, field, created);
    Ok(Gc::<Dict>::exact(created).expect("fresh dict"))
}

fn proto_keys(rt: &Rt, class: Gc<Type>) -> Option<Gc<Dict>> {
    field_dict(rt, class, PROTO_KEYS)
}

fn static_keys(rt: &Rt, class: Gc<Type>) -> Option<Gc<Dict>> {
    field_dict(rt, class, STATIC_KEYS)
}

fn static_values(rt: &Rt, class: Gc<Type>) -> Option<Gc<Dict>> {
    field_dict(rt, class, STATIC_VALUES)
}

fn state_bits(rt: &Rt, class: Gc<Type>) -> i64 {
    let view = class.js_prototype.get();
    if !view.is_obj() {
        return 0;
    }
    let bits = instance::field(rt, view, STATE);
    if bits.is_int() { bits.as_int() } else { 0 }
}

fn set_state_bit(rt: &mut Rt, class: Gc<Type>, bit: i64) -> PyResult<()> {
    let bits = state_bits(rt, class) | bit;
    let view = view_object(rt, class)?;
    instance::set_field(rt, view, STATE, int_value(bits));
    Ok(())
}

fn flags_value(flags: u32) -> Value {
    int_value(i64::from(flags))
}

fn flags_of(value: Value) -> Option<u32> {
    value.is_int().then(|| value.as_int() as u32)
}

fn private_key(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| string::code_points(text).next() == Some(u32::from(b'#')))
}

fn text_is(key: Value, literal: &str) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| str_is(text, literal))
}

fn is_constructor_key(key: Value) -> bool {
    text_is(key, "constructor")
}

/// `length`, `name` and `prototype`: the constructor's own keys with computed defaults.
fn is_reserved(key: Value) -> bool {
    text_is(key, "length") || text_is(key, "name") || text_is(key, "prototype")
}

/// A Python special name (`__name__`), which a class resolves through Python as before
/// when it has no JS property of that name.
fn is_python_name(key: Value) -> bool {
    let Some(text) = Gc::<Str>::exact(key) else { return false };
    let bytes = string::narrow_units(&text);
    bytes.is_some_and(|bytes| bytes.len() > 4 && bytes.starts_with(b"__") && bytes.ends_with(b"__"))
        && !str_is(text, "__proto__")
}

fn namespace_get(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<Value>> {
    dict::lookup(rt, type_namespace(class), key)
}

/// Writes (or with `None` removes) the namespace entry `key` of `class` and bumps the
/// versions of the class and its subclasses.
fn write_namespace(rt: &mut Rt, class: Gc<Type>, key: Value, value: Option<Value>) -> PyResult<()> {
    if !class.has_flags(TypeFlags::IMMUTABLE)
        && let Some(text) = Gc::<Str>::exact(key)
    {
        if value.is_none() && mro::own_attribute(class, text).is_none() {
            return Ok(());
        }
        return typeops::type_setattr(rt, class, key, value);
    }
    let key = match Gc::<Str>::exact(key) {
        Some(text) => intern::intern(rt, text)?,
        None => key,
    };
    let namespace = type_namespace(class);
    match value {
        Some(value) => dict::setitem(rt, namespace, key, value)?,
        None if dict::lookup(rt, namespace, key)?.is_some() => dict::delitem(rt, namespace, key)?,
        None => return Ok(()),
    }
    slots::type_modified(rt, class, Change::Attribute)
}

/// The implicit attribute bits of a class body's namespace entry: a JS method or an
/// accessor.
fn implicit_flags(rt: &Rt, key: Value, value: Value) -> Option<u32> {
    if text_is(key, "__init__") || private_key(key) {
        return None;
    }
    if Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS)) {
        Some(METHOD)
    } else if rt.is_exact(value, BuiltinType::Property) {
        Some(GETTER)
    } else {
        None
    }
}

/// The attribute bits of the prototype's own property `key`, if it has one.
/// Whether the prototype view of the class `class` has `key` as an own member (a static
/// sharing its namespace does not count); `None` when the lookup itself fails.
pub(super) fn proto_has(rt: &mut Rt, class: Gc<Type>, key: Value) -> Option<bool> {
    proto_flags(rt, class, key).ok().map(|flags| flags.is_some())
}

fn proto_flags(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<u32>> {
    if private_key(key) {
        return Ok(None);
    }
    if let Some(table) = proto_keys(rt, class) {
        return Ok(dict::lookup(rt, table, key)?.and_then(flags_of));
    }
    if is_constructor_key(key) {
        return Ok(Some(METHOD));
    }
    Ok(namespace_get(rt, class, key)?.and_then(|value| implicit_flags(rt, key, value)))
}

/// The member a namespace entry holds for JS: the value inside a read-only or unbound
/// wrapper.
fn unwrap_member(rt: &Rt, value: Value) -> Value {
    if let Some(data) = native::get::<ReadOnly>(&value) {
        return data.value;
    }
    if rt.is_exact(value, BuiltinType::StaticMethod) {
        return descr::wrapped_callable(rt, value).unwrap_or(value);
    }
    value
}

/// An accessor's halves from its `property` object; an absent half is `undefined`.
fn halves(property: Value) -> (Value, Value) {
    let half = |value: Option<Value>| {
        value.filter(|v| !v.is_none()).map_or(Value::UNDEFINED, |v| receiver_adapted(v).unwrap_or(v))
    };
    (half(descr::cached_getter(property)), half(descr::cached_setter(property)))
}

/// The halves of a prototype accessor's `property` as Python's attribute protocol calls
/// them, with the instance as the first argument: a function that takes `this` some other
/// way (a `this`-using function, a plain function, a proxy) is wrapped in [`THIS_GET`] or
/// [`THIS_SET`], so every path reading the member through the namespace (instance lookup,
/// the method caches, traced member loads) runs it with the instance as `this`.
fn proto_accessor(rt: &mut Rt, getter: Value, setter: Value) -> PyResult<Value> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, getter);
        roots.set(1, setter);
        let getter = receiver_half(rt, getter, &THIS_GET)?;
        roots.set(0, getter);
        let setter = receiver_half(rt, roots[1], &THIS_SET)?;
        new_accessor(rt, roots[0], setter)
    })
}

/// Whether Python's attribute protocol, which passes the instance as a member's first
/// argument, gives `value` its `this`: JS class member code (`METHOD`, with or without
/// `JS_THIS`) or a native taking `this` first.
fn receives_positional_this(value: Value) -> bool {
    match Gc::<Function>::exact(value) {
        Some(function) => function.code().has_flags(CodeFlags::METHOD),
        None => super::native_takes_this(value) || matches!(descr::native_entry(value), Some(descr::NativeEntry::Unbound { .. })),
    }
}

/// `half` itself when Python's positional receiver is its `this`, else its adapter.
fn receiver_half(rt: &mut Rt, half: Value, adapter: &'static MethodDef) -> PyResult<Value> {
    if half.is_undefined() || receives_positional_this(half) {
        return Ok(half);
    }
    descr::new_native_function(rt, adapter, half)
}

/// The JS function a [`THIS_GET`] or [`THIS_SET`] adapter runs.
fn receiver_adapted(value: Value) -> Option<Value> {
    match descr::native_entry(value)? {
        descr::NativeEntry::Bound { def, bound }
            if core::ptr::eq(def, &THIS_GET) || core::ptr::eq(def, &THIS_SET) =>
        {
            Some(bound)
        }
        _ => None,
    }
}

/// A prototype accessor's getter as Python calls it: the JS getter with `this` the instance.
static THIS_GET: MethodDef =
    MethodDef::method("get", NativeFn::Positional { min: 1, max: 1, f: this_get }).with_js_receiver();
/// A prototype accessor's setter as Python calls it: the JS setter with `this` the instance.
static THIS_SET: MethodDef =
    MethodDef::method("set", NativeFn::Positional { min: 2, max: 2, f: this_set }).with_js_receiver();

fn this_get(rt: &mut Rt, function: Value, args: &[Value]) -> PyResult<Value> {
    call_this(rt, function, args[0], &[])
}

fn this_set(rt: &mut Rt, function: Value, args: &[Value]) -> PyResult<Value> {
    call_this(rt, function, args[0], &[args[1]])?;
    Ok(Value::UNDEFINED)
}

fn new_accessor(rt: &mut Rt, getter: Value, setter: Value) -> PyResult<Value> {
    let none = |value: Value| if value.is_undefined() { Value::NONE } else { value };
    let class = rt.ty(BuiltinType::Property).value(rt);
    call::call(rt, class, &[none(getter), none(setter)], Value::NONE)
}

/// The halves of the accessor member `key` whose namespace entry is `raw`: a `property`,
/// or a builtin's native getter, whose functions are made once.
fn accessor_halves(rt: &mut Rt, class: Gc<Type>, key: Value, raw: Option<Value>) -> PyResult<(Value, Value)> {
    let Some(raw) = raw else { return Ok((Value::UNDEFINED, Value::UNDEFINED)) };
    if rt.is_exact(raw, BuiltinType::Property) {
        return Ok(halves(raw));
    }
    if let Some(data) = late_accessor(raw) {
        return Ok((data.getter, data.setter));
    }
    if let Some(cache) = field_dict(rt, class, ACCESSORS)
        && let Some(property) = dict::lookup(rt, cache, key)?
    {
        return Ok(halves(property));
    }
    if descr::getset_owner(raw).is_none() {
        return Ok((Value::UNDEFINED, Value::UNDEFINED));
    }
    let writable = descr::native_def(raw)
        .is_some_and(|def| matches!(def.kind, MethodKind::GetSet(..) | MethodKind::ForeignGetSet(..)));
    rooted(rt, 4, |rt, roots| {
        roots.set(0, key);
        roots.set(3, raw);
        let getter = descr::new_native_function(rt, &ACCESSOR_GET, raw)?;
        roots.set(1, getter);
        let setter = if writable {
            descr::new_native_function(rt, &ACCESSOR_SET, raw)?
        } else {
            Value::UNDEFINED
        };
        roots.set(2, setter);
        let property = new_accessor(rt, getter, setter)?;
        let cache = field_dict_or_new(rt, class, ACCESSORS)?;
        dict::setitem(rt, cache, key, property)?;
        Ok((getter, setter))
    })
}

/// The functions made for a builtin's native accessor: they take `this` first.
static ACCESSOR_GET: MethodDef =
    MethodDef::method("get", NativeFn::Positional { min: 1, max: 1, f: accessor_get }).with_js_receiver();
static ACCESSOR_SET: MethodDef =
    MethodDef::method("set", NativeFn::Positional { min: 2, max: 2, f: accessor_set }).with_js_receiver();

/// The getter function of a native accessor (bound to its descriptor): the descriptor's
/// checked read of `this`.
fn accessor_get(rt: &mut Rt, descriptor: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    let owner = rt.type_of(this).value(rt);
    slots::descr_get(rt, descriptor, Some(this), owner)
}

/// The setter function of a native accessor: the descriptor's checked store.
fn accessor_set(rt: &mut Rt, descriptor: Value, args: &[Value]) -> PyResult<Value> {
    slots::descr_set(rt, descriptor, args[0], Some(args[1]))?;
    Ok(Value::UNDEFINED)
}

/// `[[GetOwnProperty]]` of the prototype view of `class`.
fn proto_own(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<Property>> {
    let Some(flags) = proto_flags(rt, class, key)? else { return Ok(None) };
    let raw = namespace_get(rt, class, key)?;
    if flags & ACCESSOR != 0 {
        let (getter, setter) = accessor_halves(rt, class, key, raw)?;
        return Ok(Some(Property::from_parts(flags, Value::UNDEFINED, getter, setter)));
    }
    let value = match raw {
        Some(raw) => unwrap_member(rt, raw),
        None if is_constructor_key(key) => class.value(rt),
        None => Value::UNDEFINED,
    };
    Ok(Some(Property::from_parts(flags, value, Value::UNDEFINED, Value::UNDEFINED)))
}

/// The attribute bits of the constructor's own property `key`, if it has one.
fn static_flags(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<u32>> {
    if let Some(table) = static_keys(rt, class) {
        return Ok(dict::lookup(rt, table, key)?.and_then(flags_of));
    }
    Ok(if text_is(key, "prototype") {
        Some(FROZEN)
    } else if is_reserved(key) {
        Some(HIDDEN_CONSTANT)
    } else {
        None
    })
}

fn has_static_value(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<bool> {
    match static_values(rt, class) {
        Some(values) => Ok(dict::lookup(rt, values, key)?.is_some()),
        None => Ok(false),
    }
}

/// The namespace entry of the static `key`: present, and not a prototype member's slot.
fn namespace_static(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<Value>> {
    if proto_flags(rt, class, key)?.is_some() {
        return Ok(None);
    }
    namespace_get(rt, class, key)
}

fn put_static_value(rt: &mut Rt, class: Gc<Type>, key: Value, value: Value) -> PyResult<()> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, value);
        let values = field_dict_or_new(rt, class, STATIC_VALUES)?;
        dict::setitem(rt, values, key, value)
    })
}

fn drop_static_value(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<()> {
    if let Some(values) = static_values(rt, class)
        && dict::lookup(rt, values, key)?.is_some()
    {
        dict::delitem(rt, values, key)?;
    }
    Ok(())
}

/// The JS function a namespace static holds: a wrapper's callable, a builtin static
/// method's function, or plain data as itself. A builtin class method marked
/// [`MethodDef::js_receiver`] stays the unbound descriptor,
/// so a call binds the class it was read from (`Uint8Array.from`, a subclass's `from`, or
/// `from.call(C, …)`); other class methods bind `class`.
fn unwrap_static(rt: &mut Rt, class: Gc<Type>, value: Value) -> PyResult<Value> {
    if let Some(function) = descr::wrapped_callable(rt, value) {
        return Ok(function);
    }
    if rt.is_exact(value, BuiltinType::ClassMethodDescriptor) && !super::native_takes_this(value) {
        let owner = class.value(rt);
        return slots::descr_get(rt, value, None, owner);
    }
    Ok(value)
}

/// The JS `length` of a class: its constructor's (a native `__init__`'s `js_length`, for an
/// open class).
fn class_length(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let init = Gc::<Str>::exact(rt.name(Name::Init)).expect("interned __init__ name");
    let own = mro::own_attribute(class, init);
    if let Some(length) = own.and_then(descr::native_def).and_then(|def| def.js_length) {
        return Ok(int_value(i64::from(length)));
    }
    let Some(function) = own.and_then(Gc::<Function>::exact) else {
        return Ok(int_value(0));
    };
    let code = function.code();
    if let Some(length) = crate::code::js_function_length(super::vm_of(rt), code)? {
        return Ok(int_value(i64::from(length)));
    }
    let hidden = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
    Ok(int_value(i64::try_from(code.argcount().saturating_sub(hidden)).unwrap_or(0)))
}

/// `[[GetOwnProperty]]` of the constructor `class`.
fn static_own(rt: &mut Rt, class: Gc<Type>, key: Value) -> PyResult<Option<Property>> {
    let Some(flags) = static_flags(rt, class, key)? else { return Ok(None) };
    if let Some(values) = static_values(rt, class)
        && let Some(value) = dict::lookup(rt, values, key)?
    {
        if flags & ACCESSOR != 0 {
            let (getter, setter) = halves(value);
            return Ok(Some(Property::from_parts(flags, Value::UNDEFINED, getter, setter)));
        }
        return Ok(Some(Property::from_parts(flags, value, Value::UNDEFINED, Value::UNDEFINED)));
    }
    let value = if let Some(raw) = namespace_static(rt, class, key)? {
        unwrap_static(rt, class, raw)?
    } else if text_is(key, "length") {
        class_length(rt, class)?
    } else if text_is(key, "name") {
        class.name.get()
    } else if text_is(key, "prototype") {
        prototype_object(rt, class)?
    } else {
        Value::UNDEFINED
    };
    Ok(Some(Property::from_parts(flags, value, Value::UNDEFINED, Value::UNDEFINED)))
}

/// Which view an operation addresses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Proto,
    Static,
}

fn own(rt: &mut Rt, side: Side, class: Gc<Type>, key: Value) -> PyResult<Option<Property>> {
    match side {
        Side::Proto => proto_own(rt, class, key),
        Side::Static => static_own(rt, class, key),
    }
}

fn extensible(rt: &Rt, side: Side, class: Gc<Type>) -> bool {
    let bit = if side == Side::Proto { PROTO_SEALED } else { CTOR_SEALED };
    state_bits(rt, class) & bit == 0
}

/// The view `obj` is and the class behind it.
fn resolve(rt: &Rt, obj: Value) -> Option<(Side, Gc<Type>)> {
    if let Some(class) = owner(obj) {
        return Some((Side::Proto, class));
    }
    Gc::<Type>::downcast(obj)
        .filter(|&class| has_view(class) && ordinary_metatype_get(rt, class))
        .map(|class| (Side::Static, class))
}

fn is_key(rt: &Rt, key: Value) -> bool {
    key.is_str() || symbols::is_symbol_value(key) && symbols::is_symbol(rt, key)
}

/// Makes [`PROTO_KEYS`] complete: the virtual `constructor`, then the implicit members in
/// namespace order.
fn materialize_proto(rt: &mut Rt, class: Gc<Type>) -> PyResult<Gc<Dict>> {
    if let Some(table) = proto_keys(rt, class) {
        return Ok(table);
    }
    let namespace = type_namespace(class);
    let created = dict::new(rt)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, created);
        let table = Gc::<Dict>::exact(created).expect("fresh dict");
        let key = super::name(rt, "constructor")?;
        dict::setitem(rt, table, key, flags_value(METHOD))?;
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
            if let Some(flags) = implicit_flags(rt, key, value) {
                dict::setitem(rt, table, key, flags_value(flags))?;
            }
        }
        let view = view_object(rt, class)?;
        instance::set_field(rt, view, PROTO_KEYS, created);
        Ok(table)
    })
}

/// Makes [`STATIC_KEYS`] complete: `length`, `name` and `prototype`.
fn materialize_statics(rt: &mut Rt, class: Gc<Type>) -> PyResult<Gc<Dict>> {
    if let Some(table) = static_keys(rt, class) {
        return Ok(table);
    }
    let created = dict::new(rt)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, created);
        let table = Gc::<Dict>::exact(created).expect("fresh dict");
        for (key, flags) in [("length", HIDDEN_CONSTANT), ("name", HIDDEN_CONSTANT), ("prototype", FROZEN)] {
            let key = super::name(rt, key)?;
            dict::setitem(rt, table, key, flags_value(flags))?;
        }
        let view = view_object(rt, class)?;
        instance::set_field(rt, view, STATIC_KEYS, created);
        Ok(table)
    })
}

/// Stores the prototype own property `key` as `property`.
fn store_proto(rt: &mut Rt, class: Gc<Type>, key: Value, property: Property) -> PyResult<()> {
    rooted(rt, 5, |rt, roots| {
        roots.set(0, key);
        roots.set(1, property.value());
        roots.set(2, property.getter());
        roots.set(3, property.setter());
        let was_member = proto_flags(rt, class, key)?.is_some();
        // Moving a static aside or editing membership can invalidate a lookup even
        // if the subsequent namespace write is a no-op or fails.
        slots::type_modified(rt, class, Change::Attribute)?;
        // A static in the slot moves aside first.
        if !was_member
            && static_flags(rt, class, key)?.is_some()
            && !has_static_value(rt, class, key)?
            && let Some(raw) = namespace_get(rt, class, key)?
        {
            let value = unwrap_static(rt, class, raw)?;
            put_static_value(rt, class, key, value)?;
        }
        let table = materialize_proto(rt, class)?;
        dict::setitem(rt, table, key, flags_value(property.flags()))?;
        if let Some(cache) = field_dict(rt, class, ACCESSORS)
            && dict::lookup(rt, cache, key)?.is_some()
        {
            dict::delitem(rt, cache, key)?;
        }
        let value = property.value();
        let stored = if property.accessor() && instances_may_hold_own(rt, class) {
            let ty = registered(rt, &LATE_ACCESSOR_TYPE)?;
            Some(native::alloc(rt, ty, LateAccessor { getter: property.getter(), setter: property.setter(), key })?)
        } else if property.accessor() {
            Some(proto_accessor(rt, property.getter(), property.setter())?)
        } else if is_constructor_key(key) && property.writable() && value == class.value(rt) {
            None
        } else if !property.writable() {
            let ty = registered(rt, &READ_ONLY_TYPE)?;
            Some(native::alloc(rt, ty, ReadOnly { value, key })?)
        } else if Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
            && !receives_positional_this(value)
        {
            // Python's protocol would bind the instance as the first argument of a JS
            // function that takes `this` otherwise; the wrapper hands back the function.
            let ty = rt.ty(BuiltinType::StaticMethod);
            let wrapper = instance::new(rt, ty)?;
            instance::set_field(rt, wrapper, descr::WRAPPED_CALLABLE_FIELD, value);
            Some(wrapper)
        } else {
            Some(value)
        };
        if let Some(stored) = stored {
            roots.set(4, stored);
        }
        write_namespace(rt, class, key, stored)
    })
}

/// Stores the constructor's own property `key` as `property`.
fn store_static(rt: &mut Rt, class: Gc<Type>, key: Value, property: Property) -> PyResult<()> {
    rooted(rt, 4, |rt, roots| {
        roots.set(0, key);
        roots.set(1, property.value());
        roots.set(2, property.getter());
        roots.set(3, property.setter());
        slots::type_modified(rt, class, Change::Attribute)?;
        let table = materialize_statics(rt, class)?;
        dict::setitem(rt, table, key, flags_value(property.flags()))?;
        let slot_free = !is_reserved(key) && proto_flags(rt, class, key)?.is_none();
        let value = property.value();
        let in_namespace = slot_free
            && !property.accessor()
            && !value.is_func()
            && !super::is_callable(rt, value)
            && !slots::is_descriptor(rt, value);
        if in_namespace {
            drop_static_value(rt, class, key)?;
            return write_namespace(rt, class, key, Some(value));
        }
        let stored = if property.accessor() {
            new_accessor(rt, property.getter(), property.setter())?
        } else {
            value
        };
        put_static_value(rt, class, key, stored)?;
        if slot_free {
            write_namespace(rt, class, key, None)?;
        }
        Ok(())
    })
}

fn store(rt: &mut Rt, side: Side, class: Gc<Type>, key: Value, property: Property) -> PyResult<()> {
    match side {
        Side::Proto => store_proto(rt, class, key, property),
        Side::Static => store_static(rt, class, key, property),
    }
}

/// `[[Delete]]` of an own property already found configurable.
fn remove(rt: &mut Rt, side: Side, class: Gc<Type>, key: Value) -> PyResult<()> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        slots::type_modified(rt, class, Change::Attribute)?;
        match side {
            Side::Proto => {
                let table = materialize_proto(rt, class)?;
                dict::delitem(rt, table, key)?;
                if !(static_flags(rt, class, key)?.is_some() && !has_static_value(rt, class, key)?) {
                    write_namespace(rt, class, key, None)?;
                }
            }
            Side::Static => {
                let table = materialize_statics(rt, class)?;
                dict::delitem(rt, table, key)?;
                drop_static_value(rt, class, key)?;
                if !is_reserved(key) && proto_flags(rt, class, key)?.is_none() {
                    write_namespace(rt, class, key, None)?;
                }
            }
        }
        Ok(())
    })
}

/// The next object of a view's prototype chain.
fn chain_parent(rt: &mut Rt, side: Side, class: Gc<Type>) -> PyResult<Value> {
    match side {
        Side::Proto if let Some(parent) = parent_override(rt, class) => Ok(parent),
        Side::Proto => match first_base(class) {
            Some(parent) if has_view(parent) => prototype_object(rt, parent),
            // A base standing in for a JS function (`class X extends F`) keeps F's
            // `prototype` in its namespace.
            Some(parent) => match foreign_prototype(rt, parent)? {
                Some(proto) => Ok(proto),
                None => Ok(state_rt(rt, &JS_OBJECT_PROTO_KEY)),
            },
            None => Ok(state_rt(rt, &JS_OBJECT_PROTO_KEY)),
        },
        Side::Static => Ok(constructor_parent(rt, class)),
    }
}

/// The `[[Prototype]]` `Object.setPrototypeOf` gave the prototype view of `class`.
fn parent_override(rt: &Rt, class: Gc<Type>) -> Option<Value> {
    (state_bits(rt, class) & PROTO_REPARENTED != 0).then(|| instance::field(rt, class.js_prototype.get(), PARENT))
}

/// Whether the JS prototype chain of instances of `class` left its Python bases: the
/// prototype of `class` or of a base was given another `[[Prototype]]`. Python's attribute
/// protocol and subtype checks then no longer describe it; every such change bumps the
/// versions of the class and its subclasses.
#[inline]
pub fn reparented(rt: &Rt, class: Gc<Type>) -> bool {
    let version = class.version.get();
    if version != 0 && class.js_ordinary_mro_version.get() == version {
        return false;
    }
    reparented_walk(rt, class, version)
}

/// [`reparented`] when the class's version has not recorded the answer: its bases' views.
#[cold]
#[inline(never)]
fn reparented_walk(rt: &Rt, class: Gc<Type>, version: u32) -> bool {
    if mro::mro_types(class).any(|base| has_view(base) && state_bits(rt, base) & PROTO_REPARENTED != 0) {
        return true;
    }
    class.js_ordinary_mro_version.set(version);
    false
}

/// `[[SetPrototypeOf]]` of a prototype view or a class: any object or `null`, unless that
/// makes a cycle or the view or class is not extensible. `None` for other values.
pub(super) fn set_prototype(rt: &mut Rt, obj: Value, proto: Value) -> PyResult<Option<Outcome>> {
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    if chain_parent(rt, side, class)? == proto {
        return Ok(Some(Ok(())));
    }
    if !extensible(rt, side, class) {
        return Ok(Some(Err("Attempted to assign to readonly property.")));
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, proto);
        if !properties::ordinary_chain_accepts(rt, obj, proto)? {
            return Ok(Some(Err("Cyclic __proto__ value")));
        }
        let view = view_object(rt, class)?;
        let (field, bit) = match side {
            Side::Proto => (PARENT, PROTO_REPARENTED),
            Side::Static => (CTOR_PARENT, CTOR_REPARENTED),
        };
        instance::set_field(rt, view, field, roots[1]);
        set_state_bit(rt, class, bit)?;
        // Member loads, method caches, `instanceof` answers and traces that resolved
        // through the Python bases miss from now on; a class's subclasses inherit its
        // statics through it.
        slots::type_modified(rt, class, Change::Attribute)?;
        Ok(Some(Ok(())))
    })
}

/// Whether `Object.setPrototypeOf(class, parent)` replaced the `[[Prototype]]` of the class
/// `class`, so `super(…)` in its constructor calls that parent rather than its Python base's
/// `__init__` ([`reparented_super_constructor`]). Pinned by the class version.
pub fn constructor_reparented(rt: &Rt, class: Gc<Type>) -> bool {
    has_view(class) && state_bits(rt, class) & CTOR_REPARENTED != 0
}

/// `super(…)` in the derived constructor of `class`, whose constructor's `[[Prototype]]`
/// `Object.setPrototypeOf` replaced: the callable that initializes `this` as that parent
/// constructs, as `LOAD_SUPER_METHOD` stages it (`method`: the callable and its receiver,
/// else a callable bound to `this` and `NO_SELF`). A class gives its `__init__`, a
/// constructor function itself with `this` bound; anything else is a `TypeError`, as
/// `super(…)` reports a parent that is not a constructor. `None` for a class whose parent
/// was not replaced (Python's MRO answers).
pub fn reparented_super_constructor(
    rt: &mut Rt,
    class: Gc<Type>,
    this: Value,
    method: bool,
) -> PyResult<Option<(Value, Value)>> {
    if !constructor_reparented(rt, class) {
        return Ok(None);
    }
    let parent = constructor_parent(rt, class);
    rooted(rt, 3, |rt, roots| {
        roots.set(0, parent);
        roots.set(1, this);
        if let Some(base) = Gc::<Type>::downcast(parent) {
            let Some(init) = mro::lookup_name(rt, base, Name::Init) else {
                return Err(type_error(rt, "Super constructor has no initializer"));
            };
            roots.set(2, init);
            if method && rt.has_type_flags(init, TypeFlags::METHOD_DESCRIPTOR) {
                return Ok(Some((roots[2], roots[1])));
            }
            let bound = if slots::is_descriptor(rt, init) {
                slots::descr_get(rt, init, Some(roots[1]), roots[0])?
            } else {
                init
            };
            return Ok(Some((bound, Value::NO_SELF)));
        }
        if is_js_object(parent) && !parent.is_none() && super::proxy::is_constructor(rt, parent)? {
            if method {
                let receiver = if binds_receiver(parent) { roots[1] } else { Value::NO_SELF };
                return Ok(Some((roots[0], receiver)));
            }
            let bound = super::protos::bind_this(rt, roots[0], roots[1])?;
            return Ok(Some((bound, Value::NO_SELF)));
        }
        let shown = if parent.is_none() { "null".to_owned() } else { ops_helpers::to_text(rt, parent)? };
        Err(type_error(rt, format_args!("Super constructor {shown} of anonymous class is not a constructor")))
    })
}

/// Whether `obj` is an instance whose `[[Prototype]]` `Object.setPrototypeOf` replaced
/// ([`INSTANCE_PROTO`]): its own properties, then the chain from that prototype, answer
/// every lookup.
#[inline]
pub(super) fn has_instance_proto(rt: &Rt, obj: Value) -> bool {
    obj.is_obj() && {
        let class = rt.type_of(obj);
        has_view(class) && state_bits(rt, class) & INSTANCE_PROTO != 0
    }
}

/// Whether a store to the ordinary instance `obj` is the ordinary `[[Set]]` along its JS
/// chain: its class or a prototype on its chain was reparented, so Python's attribute
/// protocol no longer describes the setters and read-only members it would meet.
pub(super) fn follows_js_chain(rt: &Rt, obj: Value) -> bool {
    ordinary_instance(rt, obj) && {
        let class = rt.type_of(obj);
        reparented(rt, class) && attribute::uses_generic_getattribute(rt, class)
    }
}

/// `[[Get]]`/`HasProperty` of an instance of a [`reparented`] class: its own properties
/// (the instance dict), then the JS chain from its class's prototype, so members of
/// Python bases past the change stay hidden. Outer `None` for other values and Python
/// special names.
pub(super) fn reparented_instance_lookup(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let class = rt.type_of(obj);
    if !reparented(rt, class) || !is_key(rt, key) || is_python_name(key) || !attribute::uses_generic_getattribute(rt, class) {
        return Ok(None);
    }
    if let Some(storage) = attrs::existing_dict(rt, obj)
        && let Some(property) = properties::own(rt, storage, key)?
    {
        return Ok(Some(Some(if read { property.read(rt, obj)? } else { Value::TRUE })));
    }
    instance_lookup(rt, obj, key, read)
}

/// The namespace `prototype` of a base without views when it is a JS object.
fn foreign_prototype(rt: &mut Rt, base: Gc<Type>) -> PyResult<Option<Value>> {
    if base == rt.ty(BuiltinType::Object) {
        return Ok(None);
    }
    let key = rt.name(Name::Prototype);
    Ok(dict::lookup(rt, type_namespace(base), key)?.filter(|&value| is_js_object(value) && !value.is_none()))
}

/// The JS function a base type stands in for (`class X extends F`): its namespace's
/// `__js_constructor__`.
fn function_of_base(rt: &Rt, base: Gc<Type>) -> Option<Value> {
    if has_view(base) || base == rt.ty(BuiltinType::Object) {
        return None;
    }
    let namespace = type_namespace(base);
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        if text_is(key, "__js_constructor__") {
            return Some(value);
        }
    }
    None
}

/// `[[GetPrototypeOf]]` of a class: its base class (or the JS function a base stands in
/// for), or `Function.prototype` past the JS classes and Python classes (`object`, builtin
/// bases such as `Exception`).
fn constructor_parent(rt: &Rt, class: Gc<Type>) -> Value {
    if state_bits(rt, class) & CTOR_REPARENTED != 0 {
        return instance::field(rt, class.js_prototype.get(), CTOR_PARENT);
    }
    match first_base(class) {
        Some(base) if let Some(function) = function_of_base(rt, base) => function,
        Some(base)
            if base != rt.ty(BuiltinType::Object)
                && (has_view(base) || base.has_flags(TypeFlags::HEAP_TYPE)) =>
        {
            base.value(rt)
        }
        _ => state_rt(rt, &JS_FUNCTION_PROTO_KEY),
    }
}

/// A JS constructor chain with neither an own `key` nor a function-valued base. The
/// last lookup, on `Function.prototype`, is guarded separately from the class version.
pub(super) fn class_symbol_misses(rt: &Rt, mut class: Gc<Type>, key: Value) -> bool {
    for _ in 0..ops_helpers::MAX_CHAIN {
        if !has_view(class) || class.ty() != rt.ty(BuiltinType::Type) { return false; }
        if [Some(type_namespace(class)), static_keys(rt, class), static_values(rt, class)].into_iter().flatten()
            .any(|dict| ops_helpers::has_symbol_entry(rt, dict, key))
        {
            return false;
        }
        let next = constructor_parent(rt, class);
        if next == state_rt(rt, &JS_FUNCTION_PROTO_KEY) { return true; }
        let Some(parent) = Gc::<Type>::downcast(next) else { return false };
        class = parent;
    }
    false
}

fn found(rt: &mut Rt, property: Property, receiver: Value, read: bool) -> PyResult<Option<Value>> {
    if read { property.read(rt, receiver).map(Some) } else { Ok(Some(Value::TRUE)) }
}

/// What [`proto_lookup`] finds for the string `key` from the prototype view of `class`,
/// without running anything, for compiled code that guards the version of `class`: every
/// namespace, view key table and `[[Prototype]]` link on the walk is covered by it (a change
/// re-versions the class or a base, which re-versions `class`). `Some((Some(value), _))`: a
/// data member of a view; `Some((None, next))`: no view has `key`, and the walk continues at
/// `next`, the first prototype that is not a view. `None` for an unversioned or reparented
/// class, an accessor, an implicit member (`constructor`), a non-string key or a chain
/// longer than the views compiled code follows.
pub fn view_chain_member(rt: &mut Rt, class: Gc<Type>, key: Value) -> Option<(Option<Value>, Value)> {
    let text = Gc::<Str>::exact(key)?;
    if class.version.get() == 0 || !has_view(class) || reparented(rt, class) {
        return None;
    }
    string::hash(rt, text);
    let mut current = class;
    for _ in 0..16 {
        if let Some(flags) = proto_flags(rt, current, key).ok()? {
            if flags & ACCESSOR != 0 {
                return None;
            }
            let raw = namespace_get(rt, current, key).ok()??;
            return Some((Some(unwrap_member(rt, raw)), Value::NONE));
        }
        let next = chain_parent(rt, Side::Proto, current).ok()?;
        match owner(next) {
            Some(parent) => current = parent,
            None => return Some((None, next)),
        }
    }
    None
}

/// `[[Get]]`/`HasProperty` from the prototype view of `class`.
fn proto_lookup(rt: &mut Rt, class: Gc<Type>, receiver: Value, key: Value, read: bool) -> PyResult<Option<Value>> {
    let mut current = class;
    loop {
        if let Some(property) = proto_own(rt, current, key)? {
            return found(rt, property, receiver, read);
        }
        let next = chain_parent(rt, Side::Proto, current)?;
        if let Some(parent) = owner(next) {
            current = parent;
            continue;
        }
        return rooted(rt, 2, |rt, roots| {
            roots.set(0, key);
            roots.set(1, receiver);
            ops_helpers::lookup_chain(rt, next, receiver, key, read)
        });
    }
}

/// `[[Get]]`/`HasProperty` from the class `class`: its statics and those it inherits, then
/// `Function.prototype`. Outer `None` delegates a Python special name to Python.
fn static_lookup(rt: &mut Rt, class: Gc<Type>, receiver: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let mut current = class;
    loop {
        if let Some(property) = static_own(rt, current, key)? {
            return found(rt, property, receiver, read).map(Some);
        }
        let next = constructor_parent(rt, current);
        match Gc::<Type>::downcast(next) {
            Some(parent) if has_view(parent) => current = parent,
            Some(parent) => {
                if key.is_str() && let Some(value) = attribute::getattr_opt(rt, parent.value(rt), key)? {
                    return Ok(Some(Some(if read { value } else { Value::TRUE })));
                }
                break;
            }
            // A `null` `[[Prototype]]` (`Object.setPrototypeOf(C, null)`) ends the chain.
            None if next.is_none() => {
                return Ok(if is_python_name(key) { None } else { Some(None) });
            }
            // A JS function the class extends, or any object `Object.setPrototypeOf` gave
            // it: its own properties and prototype chain, getters run against `receiver`.
            None if next != state_rt(rt, &JS_FUNCTION_PROTO_KEY) => {
                return rooted(rt, 3, |rt, roots| {
                    roots.set(0, key);
                    roots.set(1, receiver);
                    roots.set(2, next);
                    if read {
                        let value = super::proxy::get(rt, next, key, receiver)?;
                        Ok(Some(Some(value)))
                    } else {
                        let found = super::proxy::has(rt, next, key)?;
                        Ok(Some(found.then_some(Value::TRUE)))
                    }
                });
            }
            None => break,
        }
    }
    if is_python_name(key) {
        return Ok(None);
    }
    let function_proto = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, receiver);
        ops_helpers::lookup_chain(rt, function_proto, receiver, key, read).map(Some)
    })
}

/// `[[Get]]`/`HasProperty` of the instance `obj` of a class with views once Python's
/// attribute protocol found nothing: the rest of its JS prototype chain (the virtual
/// `constructor`, a builtin's dict prototype, `Object.prototype`). `None` for other values.
///
/// A class with a view owns that chain whatever its `__getattribute__` is, so this is not
/// gated on [`attribute::uses_generic_getattribute`]: the callers run the attribute protocol
/// (or the symbol and own-property hooks) first and reach this only on a miss. The WebIDL
/// `DOMException` intercepts `name`/`message`/`code` in a native `__getattribute__` that
/// delegates everything else to the generic algorithm; the old gate hid its prototype, so
/// `e.constructor` fell through to `Object.prototype`.
pub(super) fn instance_lookup(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let class = rt.type_of(obj);
    if !has_view(class) || !is_key(rt, key) {
        return Ok(None);
    }
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    let proto = prototype_object(rt, class)?;
    if owner(proto).is_some() {
        return proto_lookup(rt, class, obj, key, read).map(Some);
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, obj);
        ops_helpers::lookup_chain(rt, proto, obj, key, read).map(Some)
    })
}

/// Whether [`instance_lookup`] of `key` on an instance of `class` misses every
/// prototype view and ends at `Object.prototype`, given that `class`'s members (its MRO)
/// lack `key`: no view on the way declares it (the virtual `constructor`, a proto key table
/// entry) and each view's next object is the next view or, past the last, `Object.prototype`.
/// Never allocates or runs JS; `false` when that cannot be told cheaply.
///
/// Everything read here is pinned by `class.version`: namespaces, proto key and static
/// tables, and the reparented bit change only with `type_modified` of the class, which
/// reaches its subclasses. The caller guards `Object.prototype` itself.
pub(crate) fn instance_lookup_misses(rt: &mut Rt, class: Gc<Type>, value: Value) -> bool {
    if !is_key(rt, value) || private_key(value) || is_python_name(value) || is_constructor_key(value) {
        return false;
    }
    let prototype = prototype_text(rt);
    let mut current = class;
    for _ in 0..ops_helpers::MAX_CHAIN {
        if !has_view(current) || state_bits(rt, current) & PROTO_REPARENTED != 0 {
            return false;
        }
        // `prototype_object(current)` is the view (else the walk leaves the views).
        let keys = proto_keys(rt, current);
        if !keys.is_some_and(|table| dict::len(table) != 0)
            && (static_values(rt, current).is_some_and(|values| dict::get_str(values, prototype).is_some())
                || !matches!(dict::find_fast(rt, type_namespace(current), prototype.value(rt)), Some(None)))
        {
            return false;
        }
        if let Some(table) = keys
            && !matches!(native_lookup(rt, table, value), Some(None))
        {
            return false;
        }
        match first_base(current) {
            Some(parent) if has_view(parent) => current = parent,
            Some(parent) => return parent == rt.ty(BuiltinType::Object),
            None => return true,
        }
    }
    false
}

/// `view[key]` of the prototype view `view` when a view on its chain holds `key` as a data
/// property: the class owning `view` and the value, as [`proto_lookup`] reads it. `None` for
/// any other view, key or member (an accessor, the virtual `constructor`, a member wrapped
/// for its receiver convention, a walk leaving the views), or when deciding needs Python.
/// Never allocates or runs JS.
///
/// The answer is pinned by the owner's version: a prototype member is stored through
/// [`store_proto`] and removed through [`remove`], which run `type_modified` on the class
/// and so on every class whose view inherits from it.
pub(crate) fn view_member(rt: &mut Rt, view: Value, key: Value) -> Option<(Gc<Type>, Value)> {
    let class = owner(view)?;
    if !is_key(rt, key) || private_key(key) || is_constructor_key(key) {
        return None;
    }
    let mut current = class;
    for _ in 0..ops_helpers::MAX_CHAIN {
        if state_bits(rt, current) & PROTO_REPARENTED != 0 {
            return None;
        }
        let namespace = type_namespace(current);
        let raw = native_lookup(rt, namespace, key)?;
        let flags = match proto_keys(rt, current) {
            Some(table) => native_lookup(rt, table, key)?.and_then(flags_of),
            None => raw.and_then(|raw| implicit_flags(rt, key, raw)),
        };
        if let Some(flags) = flags {
            let raw = raw?;
            if flags & ACCESSOR != 0 || rt.is_exact(raw, BuiltinType::StaticMethod) {
                return None;
            }
            return Some((class, unwrap_member(rt, raw)));
        }
        let parent = first_base(current).filter(|&parent| has_view(parent))?;
        // The parent's `prototype_object` must be its view for the walk to continue there.
        let keys = proto_keys(rt, parent);
        if !keys.is_some_and(|table| dict::len(table) != 0)
            && (static_values(rt, parent).is_some_and(|values| dict::get_str(values, prototype_text(rt)).is_some())
                || !matches!(dict::find_fast(rt, type_namespace(parent), rt.name(Name::Prototype)), Some(None)))
        {
            return None;
        }
        current = parent;
    }
    None
}

/// `class.prototype` when it is the class's prototype view, as [`static_lookup`] finds it:
/// the frozen `prototype` static, neither moved aside nor in the namespace, and no data
/// descriptor of the metaclass in the way. `None` for anything else (a builtin with a dict
/// prototype, a view not made yet). Never allocates or runs JS; pinned by `class.version`
/// (statics change through [`store_static`] and [`remove`]).
pub(crate) fn static_prototype(rt: &Rt, class: Gc<Type>) -> Option<Value> {
    if !has_view(class) || !ordinary_metatype_get(rt, class) {
        return None;
    }
    let text = prototype_text(rt);
    if mro::lookup_cached(rt, class.ty(), text).is_some_and(|found| slots::is_data_descriptor(rt, found))
        || static_keys(rt, class).is_some_and(|table| dict::get_str(table, text).is_none())
        || static_values(rt, class).is_some_and(|values| dict::get_str(values, text).is_some())
        || !matches!(dict::find_fast(rt, type_namespace(class), text.value(rt)), Some(None))
    {
        return None;
    }
    let view = class.js_prototype.get();
    (owner(view) == Some(class)).then_some(view)
}

/// The ordinary data value of a class's frozen `.prototype`, including builtin dict
/// prototypes. The class's version pins its static tables and namespace.
pub fn data_prototype(rt: &Rt, class: Gc<Type>) -> Option<Value> {
    if class.ty() != rt.ty(BuiltinType::Type) || !has_view(class) { return None; }
    let text = prototype_text(rt);
    if mro::lookup_cached(rt, class.ty(), text).is_some()
        || static_keys(rt, class).is_some_and(|table| dict::get_str(table, text).and_then(flags_of) != Some(FROZEN))
    {
        return None;
    }
    if let Some(value) = static_values(rt, class).and_then(|table| dict::get_str(table, text)) {
        return Some(value);
    }
    if proto_keys(rt, class).is_none_or(|table| dict::get_str(table, text).is_none())
        && let Some(value) = dict::lookup_fast(rt, type_namespace(class), text.value(rt))?
        && Gc::<Dict>::exact(value).is_some()
    {
        return Some(value);
    }
    static_prototype(rt, class)
}

/// `prototype_object` without allocating a new view. A constructor with prototype
/// members uses its view even when the constructor's own `prototype` is stored aside.
pub fn cached_instance_target(rt: &Rt, class: Gc<Type>) -> Option<Value> {
    if !has_view(class) { return None; }
    if proto_keys(rt, class).is_some_and(|table| dict::len(table) != 0) {
        let view = class.js_prototype.get();
        return (owner(view) == Some(class)).then_some(view);
    }
    data_prototype(rt, class)
}

/// `map[key]` for a string or symbol key without running Python (a symbol hashes and
/// compares by identity); `None` when that cannot be told.
fn native_lookup(rt: &mut Rt, map: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    if let Some(found) = dict::lookup_fast(rt, map, key) {
        return Some(found);
    }
    if !symbols::is_symbol_value(key) {
        return None;
    }
    dict::lookup(rt, map, key).inspect_err(|_| rt.clear_exception()).ok()
}

/// Outer `None` delegates to Python. `Some(None)` is a JS miss.
pub(super) fn get_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Option<Value>>> {
    property(rt, obj, key, true)
}

pub(super) fn has_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<bool>> {
    property(rt, obj, key, false).map(|found| found.map(|entry| entry.is_some()))
}

pub(super) fn property(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    if let Some(storage) = descriptor_storage(rt, obj)
        && let Some(prop) = properties::own(rt, storage, key)?
    {
        return Ok(Some(Some(if read { prop.read(rt, obj)? } else { Value::TRUE })));
    }
    if !is_key(rt, key) {
        return Ok(None);
    }
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    match side {
        Side::Proto => {
            let found = proto_lookup(rt, class, obj, key, read)?;
            Ok(Some(if read { Some(found.unwrap_or(Value::UNDEFINED)) } else { found }))
        }
        Side::Static => {
            // A data descriptor of the metaclass (a Python `property`) decides, as in Python.
            if let Some(text) = Gc::<Str>::exact(key)
                && mro::lookup_cached(rt, class.ty(), text).is_some_and(|found| slots::is_data_descriptor(rt, found))
            {
                return Ok(None);
            }
            static_lookup(rt, class, obj, key, read)
        }
    }
}

/// Lookup when a class prototype, or a class (`Object.setPrototypeOf(f, C)`, a class
/// extending a class), occurs inside another object's prototype chain: getters run against
/// `receiver`.
pub(super) fn lookup_chain(rt: &mut Rt, proto: Value, receiver: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let Some((side, class)) = resolve(rt, proto) else { return Ok(None) };
    if !is_key(rt, key) {
        return Ok(Some(None));
    }
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    match side {
        Side::Proto => proto_lookup(rt, class, receiver, key, read).map(Some),
        Side::Static => static_lookup(rt, class, receiver, key, read),
    }
}

/// `super[key]` in a method of the JS class `class` running with `this` = `receiver`:
/// `[[Get]]` from the home object's `[[Prototype]]`, getters run against `receiver`. The
/// home object is `class` when `receiver` is it or a subclass (a static method's `this`),
/// else its prototype. A key that chain lacks comes from the Python classes `class` extends
/// ([`python_base_member`]), else is `undefined`.
pub(crate) fn super_get(rt: &mut Rt, class: Gc<Type>, receiver: Value, key: Value) -> PyResult<Value> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, receiver);
        let key = properties::key(rt, key)?;
        roots.set(1, key);
        let is_static = Gc::<Type>::downcast(receiver).is_some_and(|ty| mro::is_subtype(ty, class));
        let home = if is_static { class.value(rt) } else { prototype_object(rt, class)? };
        let parent = super::proxy::get_prototype_of(rt, home)?;
        roots.set(2, parent);
        if is_js_object(parent) && !parent.is_none() && super::proxy::has(rt, parent, key)? {
            return super::proxy::get(rt, parent, key, receiver);
        }
        if !is_static
            && let Some(name) = Gc::<Str>::exact(key)
            && let Some(value) = python_base_member(rt, class, receiver, name)?
        {
            return Ok(value);
        }
        Ok(Value::UNDEFINED)
    })
}

/// The member `name` of the Python classes after `class` in the MRO of `obj`'s type that
/// the JS chain passes over (it goes from a JS class with a Python base to that base's
/// `prototype` or `Object.prototype`), bound to `obj` as Python's `super` binds it. The walk
/// ends at `object` and at a builtin JS type, whose own Python bases implement it.
fn python_base_member(rt: &mut Rt, class: Gc<Type>, obj: Value, name: Gc<Str>) -> PyResult<Option<Value>> {
    let obj_type = rt.type_of(obj);
    let object = rt.ty(BuiltinType::Object);
    let mut classes = mro::mro_types(obj_type).skip_while(|&ty| ty != class);
    classes.next();
    let found = classes
        .take_while(|&ty| ty != object && (!has_view(ty) || is_js_class(ty)))
        .filter(|&ty| !has_view(ty))
        .find_map(|ty| mro::own_attribute(ty, name));
    let Some(found) = found else { return Ok(None) };
    if !slots::is_descriptor(rt, found) {
        return Ok(Some(found));
    }
    let owner = obj_type.value(rt);
    slots::descr_get(rt, found, Some(obj), owner).map(Some)
}

/// The class body method `super.name` finds in a method of the JS class `class` for an
/// instance of `obj_type` when Python's MRO gives [`super_get`]'s answer: no prototype on
/// the way was reparented and every class searched up to the method's is a JS class (its
/// namespace holds its prototype's members). `None` otherwise, which takes [`super_get`].
/// The answer depends only on `class` and `obj_type`'s version, so the trace recorder
/// guards those and stages the method with the instance as its receiver.
pub fn super_method(rt: &Rt, class: Gc<Type>, obj_type: Gc<Type>, name: Gc<Str>) -> Option<Value> {
    if is_python_name(name.value(rt)) || reparented(rt, obj_type) {
        return None;
    }
    let mut classes = mro::mro_types(obj_type).skip_while(|&ty| ty != class);
    classes.next()?;
    for ty in classes {
        if !is_js_class(ty) {
            return None;
        }
        if let Some(found) = mro::own_attribute(ty, name) {
            let method = Gc::<Function>::exact(found).is_some_and(|f| f.code().has_flags(CodeFlags::METHOD));
            return method.then_some(found);
        }
    }
    None
}

/// The first property `key` along the chain from `start`, by the internal methods.
fn inherited(rt: &mut Rt, start: Value, key: Value) -> PyResult<Option<Property>> {
    let mut current = start;
    for _ in 0..ops_helpers::MAX_CHAIN {
        if !is_js_object(current) {
            return Ok(None);
        }
        if let Some(property) = properties::reflect_own(rt, current, key)? {
            return Ok(Some(property));
        }
        current = properties::object_prototype(rt, current)?;
    }
    Ok(None)
}

/// `OrdinarySet` with the view as its own receiver.
fn assign(rt: &mut Rt, side: Side, class: Gc<Type>, receiver: Value, key: Value, value: Value) -> PyResult<Outcome> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, receiver);
        roots.set(1, key);
        roots.set(2, value);
        let current = own(rt, side, class, key)?;
        let found = match current {
            Some(property) => Some(property),
            None => {
                let parent = chain_parent(rt, side, class)?;
                inherited(rt, parent, key)?
            }
        };
        if let Some(property) = found {
            if property.accessor() {
                if property.setter().is_undefined() {
                    return Ok(Err(READ_ONLY_MESSAGE));
                }
                call_this(rt, property.setter(), receiver, &[value])?;
                return Ok(Ok(()));
            }
            if !property.writable() {
                return Ok(Err(READ_ONLY_MESSAGE));
            }
        }
        if let Some(property) = current {
            store(rt, side, class, key, Descriptor::value_only(value).apply(Some(property)))?;
            return Ok(Ok(()));
        }
        if !extensible(rt, side, class) {
            return Ok(Err("Attempting to define property on object that is not extensible."));
        }
        store(rt, side, class, key, Property::data(value, true, true, true))?;
        Ok(Ok(()))
    })
}

/// `[[Set]]` of an ordinary JS class instance where Python's attribute protocol would not
/// see the JS prototype chain: for an instance of a [`reparented`] class, everything on the
/// chain (a setter or read-only property it inherits, else an own data property, which
/// bypasses the hidden bases' members), and for any instance the `__proto__` setter of
/// `Object.prototype`. `false` when the ordinary store applies.
///
/// Stores reach it from `set_property`'s branch for instances, for a reparented class, and
/// from the store of the `__proto__` key: an ordinary class's chain is its Python bases,
/// whose accessors Python's protocol runs.
///
/// # Errors
/// The setter's; `TypeError` for a refused store.
#[cold]
#[inline(never)]
pub(super) fn set_instance_property(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<bool> {
    let class = rt.type_of(obj);
    let hidden = reparented(rt, class);
    if !ordinary_instance(rt, obj) || !has_view(class) || !is_key(rt, key) || is_python_name(key) {
        return Ok(false);
    }
    if !hidden {
        if Gc::<Str>::exact(key).is_some_and(|text| mro::lookup_cached(rt, class, text).is_some()) {
            return Ok(false);
        }
        // The common chain: the class's views, then `Object.prototype`, which decides alone.
        if instance_lookup_misses(rt, class, key)
            && let Some(object) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))
            && properties::own(rt, object, key)?.is_none_or(|found| !found.accessor() && found.writable())
        {
            return Ok(false);
        }
    }
    rooted(rt, 4, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, key);
        roots.set(2, value);
        if properties::reflect_own(rt, obj, key)?.is_some() {
            return Ok(false);
        }
        let mut next = instance_prototype(rt, class)?;
        for _ in 0..ops_helpers::MAX_CHAIN {
            if next.is_none() || !is_js_object(next) || super::proxy::is_proxy(rt, next) {
                break;
            }
            roots.set(3, next);
            let found = match owner(next) {
                // Python's protocol answers for the class's own views.
                Some(_) if !hidden => None,
                Some(view_class) => proto_own(rt, view_class, key)?,
                None => properties::reflect_own(rt, next, key)?,
            };
            if let Some(property) = found {
                if property.accessor() {
                    let setter = property.setter();
                    if setter.is_undefined() || setter.is_none() {
                        return Err(type_error(rt, "Cannot set a property which has only a getter"));
                    }
                    call_this(rt, setter, roots[0], &[roots[2]])?;
                    return Ok(true);
                }
                if !property.writable() {
                    return Err(type_error(rt, "Cannot assign to read-only property"));
                }
                break;
            }
            next = match owner(next) {
                Some(view_class) => chain_parent(rt, Side::Proto, view_class)?,
                None => properties::object_prototype(rt, next)?,
            };
        }
        if !hidden {
            return Ok(false);
        }
        let descriptor = Descriptor::full_data(roots[2], true, true, true);
        match define_own(rt, roots[0], roots[1], &descriptor)? {
            Some(outcome) => properties::strict(rt, outcome)?,
            None => return Ok(false),
        }
        Ok(true)
    })
}

/// A JS assignment to a prototype view or a class; `false` leaves it to Python.
pub(super) fn set_property(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<bool> {
    if !is_key(rt, key) {
        return Ok(false);
    }
    let Some((side, class)) = resolve(rt, obj) else {
        // An instance of a reparented class stores through its JS chain.
        if !reparented(rt, rt.type_of(obj)) {
            return Ok(false);
        }
        return set_instance_property(rt, obj, key, value);
    };
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    if side == Side::Proto {
        if private_key(key) {
            return Err(type_error(rt, "Cannot modify a private class member through its prototype"));
        }
        if !ordinary_metatype_store(rt, class, key, Slot::SetAttr) {
            let ctor = class.value(rt);
            attribute::setattr(rt, ctor, key, value)?;
            return Ok(true);
        }
    } else {
        if !ordinary_metatype_store(rt, class, key, Slot::SetAttr) {
            return Ok(false);
        }
        if is_python_name(key) && static_flags(rt, class, key)?.is_none() {
            return Ok(false);
        }
    }
    let outcome = assign(rt, side, class, obj, key, value)?;
    properties::strict(rt, outcome)?;
    Ok(true)
}

/// `[[DefineOwnProperty]]` of an instance, a prototype view or a class.
pub(super) fn define_own(rt: &mut Rt, obj: Value, key: Value, requested: &Descriptor) -> PyResult<Option<Outcome>> {
    if let Some(storage) = materialize_instance(rt, obj)? {
        // A plain own value is a raw `__dict__` entry, which Python's lookup lets a data
        // descriptor of the class (an accessor's `property`) beat. A descriptor table, even
        // an empty one, makes the instance's own properties decide first
        // ([`descriptor_storage`]) for reads, stores and deletes alike.
        if dict::metadata(storage).is_none()
            && let Some(name) = Gc::<Str>::exact(key)
            && mro::lookup_cached(rt, rt.type_of(obj), name).is_some_and(|member| slots::is_data_descriptor(rt, member))
        {
            properties::metadata_of(rt, storage)?;
        }
        return properties::define_checked(rt, storage, key, requested).map(Some);
    }
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    if !is_key(rt, key) {
        return Ok(None);
    }
    if private_key(key) && side == Side::Proto {
        return Ok(Some(Err("Cannot define a private class member through its prototype")));
    }
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let current = own(rt, side, class, key)?;
        if current.is_none() && !extensible(rt, side, class) {
            return Ok(Some(Err("Attempting to define property on object that is not extensible.")));
        }
        if !requested.compatible(current, true) {
            return Ok(Some(Err("Attempting to change configurable attribute of an unconfigurable property.")));
        }
        store(rt, side, class, key, requested.apply(current))?;
        Ok(Some(Ok(())))
    })
}

/// `[[Delete]]` of a prototype view or a class; a refusal is the strict error.
pub(super) fn delete_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Outcome>> {
    if let Some(storage) = descriptor_storage(rt, obj) {
        return properties::remove(rt, storage, key).map(Some);
    }
    // `delete` removes an own property only: a member an ordinary instance inherits from its
    // class stays, and Python's protocol, which would run the member's deleter (a `property`
    // has none) or miss the attribute, is not consulted.
    if ordinary_instance(rt, obj)
        && let Some(name) = Gc::<Str>::exact(key)
        && attrs::instance_attribute(rt, obj, key)?.is_none()
        && mro::lookup_cached(rt, rt.type_of(obj), name).is_some_and(|member| js_member(rt, member))
    {
        return Ok(Some(Ok(())));
    }
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    if !is_key(rt, key) {
        return Ok(None);
    }
    if private_key(key) && side == Side::Proto {
        return Ok(Some(Ok(())));
    }
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    if side == Side::Static && !ordinary_metatype_store(rt, class, key, Slot::DelAttr) {
        return Ok(None);
    }
    let Some(current) = own(rt, side, class, key)? else {
        return Ok(Some(Ok(())));
    };
    if !current.configurable() {
        return Ok(Some(Err("Unable to delete property.")));
    }
    remove(rt, side, class, key)?;
    Ok(Some(Ok(())))
}

/// `[[GetOwnProperty]]` of a prototype view or a class; outer `None` for other values.
pub(super) fn own_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Option<Property>>> {
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    if !is_key(rt, key) {
        return Ok(Some(None));
    }
    if let Some(text) = Gc::<Str>::exact(key) {
        string::hash(rt, text);
    }
    own(rt, side, class, key).map(Some)
}

/// `[[OwnPropertyKeys]]` of a prototype view or a class: string keys, then symbols.
pub(super) fn own_keys(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<List>>> {
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    let mut keys = Vec::new();
    let table = match side {
        Side::Proto => proto_keys(rt, class),
        Side::Static => static_keys(rt, class),
    };
    if let Some(table) = table {
        let mut cursor = 0;
        while let Some((key, flags)) = dict::next_item(table, &mut cursor) {
            if flags_of(flags).is_some() {
                keys.push(key);
            }
        }
    } else if side == Side::Proto {
        keys.push(super::name(rt, "constructor")?);
        let mut cursor = 0;
        let namespace = type_namespace(class);
        while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
            if implicit_flags(rt, key, value).is_some() {
                keys.push(key);
            }
        }
    } else {
        for key in ["length", "name", "prototype"] {
            keys.push(super::name(rt, key)?);
        }
    }
    let out = list::with_capacity(rt, keys.len())?;
    for symbols in [false, true] {
        for &key in &keys {
            if key.is_str() != symbols {
                list::append(rt, out, key)?;
            }
        }
    }
    Ok(Some(out))
}

/// `[[PreventExtensions]]`; `None` for other values.
pub(super) fn prevent_extensions(rt: &mut Rt, obj: Value) -> PyResult<Option<()>> {
    if let Some(storage) = materialize_instance(rt, obj)? {
        properties::prevent_extensions(rt, storage)?;
        return Ok(Some(()));
    }
    let Some((side, class)) = resolve(rt, obj) else { return Ok(None) };
    set_state_bit(rt, class, if side == Side::Proto { PROTO_SEALED } else { CTOR_SEALED })?;
    Ok(Some(()))
}

/// `[[IsExtensible]]`; `None` for other values.
pub(super) fn is_extensible(rt: &Rt, obj: Value) -> Option<bool> {
    if let Some(storage) = descriptor_storage(rt, obj) {
        return Some(properties::extensible(rt, storage));
    }
    let (side, class) = resolve(rt, obj)?;
    Some(extensible(rt, side, class))
}

/// Names an anonymous class from its definition site (`{ key: class {} }`) unless it
/// defines its own `name`.
/// The reserved `name` key cannot affect a cached static method.
pub(super) fn set_inferred_name(rt: &mut Rt, class: Gc<Type>, name: Value) -> PyResult<()> {
    if !has_view(class) {
        return Ok(());
    }
    let key = super::name(rt, "name")?;
    if has_static_value(rt, class, key)? || static_flags(rt, class, key)? != Some(HIDDEN_CONSTANT) {
        return Ok(());
    }
    put_static_value(rt, class, key, name)
}

pub(super) fn get_prototype_of(rt: &mut Rt, obj: Value) -> PyResult<Option<Value>> {
    if let Some(class) = owner(obj) {
        return chain_parent(rt, Side::Proto, class).map(Some);
    }
    if let Some(class) = Gc::<Type>::downcast(obj).filter(|&ty| has_view(ty) && ordinary_metatype_get(rt, ty)) {
        return Ok(Some(constructor_parent(rt, class)));
    }
    let class = rt.type_of(obj);
    if has_view(class) && ordinary_metatype_get(rt, class) {
        return instance_prototype(rt, class).map(Some);
    }
    Ok(None)
}

/// `[[GetPrototypeOf]]` of an instance of `class`: the class's prototype, or the one
/// `Object.setPrototypeOf` gave the instance.
fn instance_prototype(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    if state_bits(rt, class) & INSTANCE_PROTO != 0 {
        return chain_parent(rt, Side::Proto, class);
    }
    prototype_object(rt, class)
}

/// `[[SetPrototypeOf]]` of an ordinary instance of a JS class (an open class's included);
/// `None` for other values.
///
/// The instance keeps its storage, its native state included, and only its class changes:
/// to the class whose prototype `proto` is, when the instance's layout fits it, and else to
/// a member-less subclass of its own class whose prototype chain continues at `proto`
/// ([`INSTANCE_PROTO`]). Every cache keyed by the old class misses, and the new class is
/// reparented, which the attribute caches, the method caches, `instanceof` and traces
/// decline.
///
/// # Errors
/// Allocation and class-creation failures.
pub(super) fn set_instance_prototype(rt: &mut Rt, obj: Value, proto: Value) -> PyResult<Option<Outcome>> {
    let class = rt.type_of(obj);
    if !ordinary_instance(rt, obj) || !has_view(class) || !ordinary_metatype_get(rt, class) {
        return Ok(None);
    }
    if instance_prototype(rt, class)? == proto {
        return Ok(Some(Ok(())));
    }
    if !properties::object_extensible(rt, obj) {
        return Ok(Some(Err(properties::REFUSED_NOT_EXTENSIBLE)));
    }
    rooted(rt, 3, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, proto);
        if !properties::ordinary_chain_accepts(rt, obj, proto)? {
            return Ok(Some(Err("Cyclic __proto__ value")));
        }
        // Own descriptor attributes stay readable under the new class.
        let described = descriptor_storage(rt, obj).is_some();
        let base = if state_bits(rt, class) & INSTANCE_PROTO != 0 {
            first_base(class).expect("an instance-prototype class has its base")
        } else {
            class
        };
        let key = super::name(rt, "__class__")?;
        // Returning to the instance's own root class switches directly back; any other
        // prototype moves to an `INSTANCE_PROTO` subclass of `base` so the instance keeps
        // its root class's private-field ownership and native internal slots.
        let target_class = match class_of_prototype(rt, proto)? {
            Some(target) if target == base => target,
            _ => instance_proto_class(rt, base, proto)?,
        };
        roots.set(2, target_class.value(rt));
        attribute::setattr(rt, roots[0], key, roots[2])?;
        if described && state_bits(rt, target_class) & INSTANCE_DESCRIPTORS == 0 {
            set_state_bit(rt, target_class, INSTANCE_DESCRIPTORS)?;
            slots::type_modified(rt, target_class, Change::Attribute)?;
        }
        Ok(Some(Ok(())))
    })
}

/// The [`INSTANCE_PROTO`] subclass of `base` whose instances have the prototype `proto`.
fn instance_proto_class(rt: &mut Rt, base: Gc<Type>, proto: Value) -> PyResult<Gc<Type>> {
    let cache = match Gc::<List>::exact(state_rt(rt, &INSTANCE_PROTO_CLASSES)) {
        Some(cache) => cache,
        None => {
            let made = list::from_slice(rt, &[])?;
            super::vm_of(rt).set_state(&INSTANCE_PROTO_CLASSES, made);
            Gc::<List>::exact(made).expect("fresh list")
        }
    };
    let base_value = base.value(rt);
    let mut index = 0;
    while let (Some(entry_base), Some(entry_proto), Some(entry)) =
        (list::item_at(cache, index), list::item_at(cache, index + 1), list::item_at(cache, index + 2))
    {
        if entry_base == base_value && entry_proto == proto {
            return Ok(Gc::<Type>::downcast(entry).expect("a cached class"));
        }
        index += 3;
    }
    rooted(rt, 4, |rt, roots| {
        roots.set(0, proto);
        roots.set(1, base_value);
        let namespace = dict::new(rt)?;
        roots.set(2, namespace);
        let namespace = Gc::<Dict>::exact(namespace).expect("fresh dict");
        for name in [Name::Module, Name::QualName] {
            let key = rt.name(name);
            if let Some(value) = dict::lookup(rt, type_namespace(base), key)? {
                dict::setitem(rt, namespace, key, value)?;
            }
        }
        let class_name = super::new_str(rt, &base.display_name().to_string())?;
        roots.set(3, class_name);
        let bases = tuple::from_slice(rt, &[roots[1]])?;
        let metatype = base.ty().value(rt);
        let made = call::call(rt, metatype, &[roots[3], bases, roots[2]], Value::NONE)?;
        roots.set(2, made);
        let ty = Gc::<Type>::downcast(made).expect("type() makes a class");
        let computed = int_value(i64::from(base.js_computed_fields.get()));
        mark_class(rt, ty, computed)?;
        // An empty key table: the view has no own property, not even `constructor`.
        field_dict_or_new(rt, ty, PROTO_KEYS)?;
        let view = view_object(rt, ty)?;
        instance::set_field(rt, view, PARENT, roots[0]);
        set_state_bit(rt, ty, PROTO_REPARENTED | INSTANCE_PROTO)?;
        if list::len(cache) >= INSTANCE_PROTO_CACHE * 3 {
            for _ in 0..3 {
                list::pop_front(rt, cache);
            }
        }
        for value in [roots[1], roots[0], roots[2]] {
            list::append(rt, cache, value)?;
        }
        Ok(ty)
    })
}

/// Appends the prototype chain's inherited enumerable string keys of the class instance
/// `obj` to `out` (`for-in`), skipping the keys `seen` (updated).
pub(super) fn append_inherited_keys(rt: &mut Rt, obj: Value, seen: Gc<Dict>, out: Gc<List>) -> PyResult<()> {
    let class = rt.type_of(obj);
    if !has_view(class) {
        return Ok(());
    }
    let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    let mut proto = instance_prototype(rt, class)?;
    rooted(rt, 2, |rt, roots: &mut RootSlots<'_>| {
        for _ in 0..ops_helpers::MAX_CHAIN {
            if !is_js_object(proto) || proto == object {
                break;
            }
            roots.set(0, proto);
            let keys = super::proxy::own_keys(rt, proto)?;
            roots.set(1, keys.value(rt));
            for index in 0..list::len(keys) {
                let key = list::item_at(keys, index).expect("own key");
                if !key.is_str() || dict::lookup(rt, seen, key)?.is_some() {
                    continue;
                }
                dict::setitem(rt, seen, key, Value::TRUE)?;
                if properties::reflect_own(rt, proto, key)?.is_some_and(Property::enumerable) {
                    list::append(rt, out, key)?;
                }
            }
            proto = properties::object_prototype(rt, proto)?;
        }
        Ok(())
    })
}
