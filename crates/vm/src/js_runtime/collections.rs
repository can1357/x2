//! JS `Map` and `Set`.
//!
//! `Map` and `Set` are static classes whose instances keep a [`table::Table`] in trailing
//! field 0 (`Set` maps each member to itself), made by the first insertion or iterator: a
//! collection without one is empty. Keys meet by SameValueZero without calling
//! Python, and `forEach` and the native `MapIterator`/`SetIterator` follow mutation made
//! while they run. `Symbol.iterator` (the `entries`/`values` descriptor) and `__iter__` make
//! `for…of`, spread and Python iteration work; the iterators are their own `Symbol.iterator`.

mod table;

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native;
use objects::string::{self, Str};
use objects::typeobj::{IterNextFn, Type};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects,
    SigRet, TypeFlags, container, instance, int, mro, object_of, typeops,
};

pub use table::Cursor;
use table::{Key, Table};

use super::ops_helpers::{get_elem, get_prop, lookup_array_index};
use super::selfhosted::{CallbackKernel, kernel_native};
use super::{
    JS_MAP_TYPE, JS_SET_TYPE, call_this, int_value, is_callable, is_js_instance, name, new_str,
    registered, type_error, type_rt,
};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// The storage field of `Map`/`Set`.
pub(super) const STORAGE: u32 = 0;
/// The trailing fields of an exact `Map` or `Set`: the storage, then the dict of own
/// properties that `native_expando::new_type` appends.
const COLLECTION_FIELDS: usize = 2;

/// The internal type of a `Map`/`Set`'s table.
static TABLE_TYPE: TypeKey = TypeKey::new("js.CollectionTable");
/// `Map.prototype.entries()` and friends.
pub(super) static MAP_ITERATOR_TYPE: TypeKey = TypeKey::new("js.MapIterator");
/// `Set.prototype.values()` and friends.
pub(super) static SET_ITERATOR_TYPE: TypeKey = TypeKey::new("js.SetIterator");
/// `Map.prototype.entries` as `install_symbols` stored it for `Map.prototype[@@iterator]`.
static MAP_ITERATOR_METHOD: StateKey = StateKey::new("js.Map.prototype Symbol.iterator");
/// `Set.prototype.values` as `install_symbols` stored it for `Set.prototype[@@iterator]`.
static SET_ITERATOR_METHOD: StateKey = StateKey::new("js.Set.prototype Symbol.iterator");

/// Creates the public `Map` and `Set` classes; private namespaces are built on first use.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    for (key, name, fields, methods) in [
        (&JS_MAP_TYPE, "Map", 1, MAP_METHODS),
        (&JS_SET_TYPE, "Set", 1, SET_METHODS),
    ] {
        let base = vm.rt.ty(BuiltinType::Object);
        let mut layout = base.layout();
        layout.fields += fields;
        let ty = super::native_expando::new_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout,
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[base],
        )?;
        vm.register_type(key, ty);
    }
    Ok(())
}

/// The private table and iterator types aren't reachable from the globals. Publish a type
/// only after its namespace is complete, so a failed allocation can be retried.
#[cold]
fn make_private_type(rt: &mut Rt, key: &'static TypeKey) -> PyResult<Gc<Type>> {
    let (name, tag) = if core::ptr::eq(key, &TABLE_TYPE) {
        ("CollectionTable", None)
    } else if core::ptr::eq(key, &MAP_ITERATOR_TYPE) {
        ("MapIterator", Some("Map Iterator"))
    } else {
        debug_assert!(core::ptr::eq(key, &SET_ITERATOR_TYPE));
        ("SetIterator", Some("Set Iterator"))
    };
    let base = rt.ty(BuiltinType::Object);
    let create = if tag.is_some() { super::native_expando::new_type } else { typeops::new_static_type };
    // An iterator keeps its state in inline fields a trace can read, write and sink.
    let layout = if tag.is_some() { instance::layout(ITER_FIELDS) } else { native::layout(0) };
    let ty = create(rt, &typeops::StaticTypeSpec {
        name,
        module: "js",
        doc: None,
        layout,
        flags: TypeFlags::NONE,
        methods: if tag.is_some() { ITERATOR_METHODS } else { &[] },
    }, &[base])?;
    if let Some(tag) = tag {
        use super::iterators::NativeKind;
        (if core::ptr::eq(key, &MAP_ITERATOR_TYPE) { NativeKind::Map } else { NativeKind::Set }).mark(ty);
        ty.iternext.set(Some(iterator_step as IterNextFn));
        super::iterators::install_iterator_symbols(rt, ty, tag)?;
    }
    super::vm_of(rt).register_type(key, ty);
    Ok(ty)
}

fn private_type(rt: &mut Rt, key: &'static TypeKey) -> PyResult<Gc<Type>> {
    type_rt(rt, key).map_or_else(|| make_private_type(rt, key), Ok)
}

/// Gives `Map` and `Set` their symbol-keyed members once the well-known
/// symbols exist. Like the other native classes, each class is its own prototype: its
/// namespace stores `Symbol.toStringTag` and `Symbol.iterator`, the very `entries`
/// (`Map`) or `values` (`Set`) descriptor.
///
/// # Errors
/// Raises when a type or method is missing; propagates allocation failures.
pub(super) fn install_symbols(rt: &mut Rt) -> PyResult<()> {
    let iterator_key = super::symbols::iterator(rt, false);
    let tag_key = super::symbols::to_string_tag(rt);
    for (key, tag, iterator, original) in [
        (&JS_MAP_TYPE, "Map", "entries", &MAP_ITERATOR_METHOD),
        (&JS_SET_TYPE, "Set", "values", &SET_ITERATOR_METHOD),
    ] {
        let namespace = super::type_namespace(registered(rt, key)?);
        let method_name = name(rt, iterator)?;
        let method = dict::lookup(rt, namespace, method_name)?
            .ok_or_else(|| rt.raise(Exc::SystemError, "a collection lost its iterator method"))?;
        dict::setitem(rt, namespace, iterator_key, method)?;
        super::vm_of(rt).set_state(original, method);
        let tag = new_str(rt, tag)?;
        dict::setitem(rt, namespace, tag_key, tag)?;
    }
    Ok(())
}

/// A fresh iterator of `value` when getting it runs no code: an exact `Map` (its `entries()`)
/// or `Set` (its `values()`) without own properties (which also excludes a changed
/// prototype) whose class still holds its builtin `@@iterator`. `None` for any other value.
pub(super) fn plain_iterator(rt: &mut Rt, value: Value) -> Option<PyResult<Value>> {
    let map = plain_iteration(rt, value)?;
    Some(new_iterator(rt, value, if map { Pick::Entries } else { Pick::Values }))
}

/// Whether getting the iterator of `value` runs no code ([`plain_iterator`]): `Some(true)` for
/// such a `Map`, `Some(false)` for a `Set`, `None` for any other value. The class's version
/// pins the `@@iterator` it checks.
pub(super) fn plain_iteration(rt: &Rt, value: Value) -> Option<bool> {
    if !value.is_obj() {
        return None;
    }
    let ty = rt.type_of(value);
    let (map, original) = if type_rt(rt, &JS_MAP_TYPE) == Some(ty) {
        (true, &MAP_ITERATOR_METHOD)
    } else if type_rt(rt, &JS_SET_TYPE) == Some(ty) {
        (false, &SET_ITERATOR_METHOD)
    } else {
        return None;
    };
    if super::native_expando::storage(rt, value).is_some() {
        return None;
    }
    // Each class is its own prototype: its namespace holds `@@iterator` before any base.
    let key = super::symbols::iterator(rt, false);
    let method = dict::lookup_fast(rt, super::type_namespace(ty), key)??;
    (method == super::state_rt(rt, original)).then_some(map)
}

/// The class of the `Map` (`map`) or `Set` iterators when it exists and keeps its fields at
/// the fixed offsets of a class without inline slots, which a trace that makes or steps one
/// relies on.
pub(super) fn trace_iterator_type(rt: &Rt, map: bool) -> Option<Gc<Type>> {
    let class = type_rt(rt, if map { &MAP_ITERATOR_TYPE } else { &SET_ITERATOR_TYPE })?;
    let layout = instance::fresh_layout(class)?;
    (layout.capacity == 0 && layout.fields_offset == abi::GcHeader::SIZE).then_some(class)
}

/// Whether `value` is a native `Map`/`Set` iterator, stepped without its JS `next`.
pub(super) fn is_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj()
        && [&MAP_ITERATOR_TYPE, &SET_ITERATOR_TYPE]
            .into_iter()
            .any(|key| type_rt(rt, key) == Some(rt.type_of(value)))
}

/// The table of a `Map`/`Set` for an insertion or an iterator, created on first use.
#[inline]
fn storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // An exact collection needs no subtype walk, with or without its table.
    if is_exact(rt, this) {
        // SAFETY: as in `exact_storage`.
        let storage = unsafe { instance::field_unchecked(this, STORAGE) };
        return if storage.is_unbound() { new_storage(rt, this) } else { Ok(storage) };
    }
    storage_slow(rt, this)
}

/// Whether `this` is an exact `Map` or `Set`.
#[inline]
fn is_exact(rt: &Rt, this: Value) -> bool {
    this.is_obj() && {
        let ty = Some(rt.type_of(this));
        ty == type_rt(rt, &JS_MAP_TYPE) || ty == type_rt(rt, &JS_SET_TYPE)
    }
}

/// Whether `object`, an instance of the exact `Map` or `Set` class `class`, has own
/// properties: its class's dict field holds their dictionary.
#[inline]
pub(super) fn exact_has_own_properties(object: Value, class: Gc<Type>) -> bool {
    // SAFETY: an instance of `class` has the fields of its layout, the dict field among them.
    let own = unsafe { instance::field_unchecked(object, u32::from(class.layout().dict_field)) };
    Gc::<Dict>::downcast(own).is_some()
}

/// The existing table of an exact `Map` or `Set`.
#[inline]
fn exact_storage(rt: &Rt, this: Value) -> Option<Value> {
    if !is_exact(rt, this) {
        return None;
    }
    // SAFETY: the exact collection types have a trailing storage field. Only
    // `new_storage` writes it, so an initialized field necessarily holds a Table.
    let storage = unsafe { instance::field_unchecked(this, STORAGE) };
    (!storage.is_unbound()).then_some(storage)
}

/// The table of a `Map`/`Set` for a read or a removal: `None` for one that has none yet,
/// which is empty.
///
/// # Errors
/// `TypeError` when `this` is not a `Map` or `Set`.
#[inline]
fn existing(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    if this.is_obj() {
        let ty = Some(rt.type_of(this));
        if ty == type_rt(rt, &JS_MAP_TYPE) || ty == type_rt(rt, &JS_SET_TYPE) {
            // SAFETY: as in `exact_storage`.
            let storage = unsafe { instance::field_unchecked(this, STORAGE) };
            return Ok((!storage.is_unbound()).then_some(storage));
        }
    }
    existing_slow(rt, this)
}

/// [`existing`] of a subclass instance.
#[cold]
fn existing_slow(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    if !is_map(rt, this) && !is_set(rt, this) {
        return Err(type_error(rt, "Map/Set method called on an incompatible receiver"));
    }
    let existing = instance::field(rt, this, STORAGE);
    Ok(native::get::<Table>(&existing).is_some().then_some(existing))
}

/// [`storage`] of a subclass instance, or of a collection whose table is not made yet.
#[cold]
fn storage_slow(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !is_map(rt, this) && !is_set(rt, this) {
        return Err(type_error(rt, "Map/Set method called on an incompatible receiver"));
    }
    let existing = instance::field(rt, this, STORAGE);
    if native::get::<Table>(&existing).is_some() {
        return Ok(existing);
    }
    new_storage(rt, this)
}

fn new_storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = private_type(rt, &TABLE_TYPE)?;
    // SAFETY: an empty table has no outgoing GC edges.
    let fresh = unsafe { native::alloc_direct_in_place::<Table>(rt, ty, |table| Table::open_at(table)) }?;
    // SAFETY: every caller passes a `Map` or `Set` (or an instance of a subclass), whose
    // first field is the storage.
    unsafe { instance::set_field_unchecked(rt, this, STORAGE, fresh) };
    Ok(fresh)
}

/// Recording-time proof for zero-argument `new Map()`/`new Set()`. Their public
/// constructors are mutable Python types; the caller guards both versions and
/// the callable in the exact staticmethod wrapper before bypassing the hooks.
pub fn empty_collection_plan(rt: &Rt, ctor: Value) -> Option<(Gc<Type>, Value, Value)> {
    use objects::{Slot, descr};
    let class = Gc::<Type>::downcast(ctor)?;
    let defs = if type_rt(rt, &JS_SET_TYPE) == Some(class) { SET_METHODS }
        else if type_rt(rt, &JS_MAP_TYPE) == Some(class) { MAP_METHODS }
        else { return None };
    if class.version.get() == 0 || class.ty().version.get() == 0
        || class.has_flags(TypeFlags::ABSTRACT) || !typeops::uses_default_type_call(rt, class)
        || typeops::instantiation_disallowed(rt, class) { return None; }
    let wrapper = class.slot(Slot::New)?;
    if !rt.is_exact(wrapper, BuiltinType::StaticMethod) { return None; }
    let target = instance::field(rt, wrapper, descr::WRAPPED_CALLABLE_FIELD);
    if !descr::native_def(target).is_some_and(|def| core::ptr::eq(def, &defs[0]))
        || !descr::native_def(class.slot(Slot::Init)?).is_some_and(|def| core::ptr::eq(def, &defs[1]))
    { return None; }
    Some((class, wrapper, target))
}

/// The instance the builtin zero-argument constructor makes: its table waits for the first
/// insertion, as after `map_init`/`set_init` of no iterable.
///
/// # Safety
/// `class` comes from the live `empty_collection_plan`, with its guards intact.
pub unsafe fn trace_empty_collection(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    new_collection(rt, class)
}

/// A new instance of the `Map` or `Set` class `class` or of a subclass: an exact class's own
/// instance as one sized allocation.
#[inline]
fn new_collection(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    instance::new_fixed::<COLLECTION_FIELDS>(rt, class)
}

/// The class and whether it is `Map` when `new ctor(items)` constructs the builtin `Map` or
/// `Set` without guest code: the class keeps its builtin `__new__` and initializer
/// ([`empty_collection_plan`]) and `items` is absent or an array the pristine array iterator
/// walks (of hole-free `[key, value]` arrays for a `Map`). `None` otherwise.
pub(super) fn quiet_class(rt: &Rt, ctor: Value, args: &[Value]) -> Option<(Gc<Type>, bool)> {
    if !ctor.is_obj() {
        return None;
    }
    let class = Gc::<Type>::downcast(ctor)?;
    let map = if type_rt(rt, &JS_SET_TYPE) == Some(class) {
        false
    } else if type_rt(rt, &JS_MAP_TYPE) == Some(class) {
        true
    } else {
        return None;
    };
    // Everything the plan reads of the class and of its metatype changes their versions.
    let versions = (class.version.get(), class.ty().version.get());
    if versions.0 == 0 || versions.1 == 0 {
        return None;
    }
    if super::control::native_constructor_versions(rt, map) != versions {
        empty_collection_plan(rt, ctor)?;
        super::control::note_native_constructor(rt, map, versions);
    }
    let iterable = args.first().copied().unwrap_or(Value::UNDEFINED);
    if !(iterable.is_none() || iterable.is_undefined()) {
        let items = Gc::<List>::exact(iterable)?;
        let entries = || {
            (0..list::len(items)).all(|index| {
                list::item_at(items, index)
                    .and_then(|entry| Gc::<List>::exact(entry))
                    .is_some_and(|entry| list::len(entry) >= 2 && !list::has_holes(entry))
            })
        };
        // The constructor feeds each item to the instance's `add`/`set`: the builtin's.
        if super::control::builtin_adder_version(rt, map) != class.version.get()
            || !super::control::plain_array_iteration(rt, iterable)
            || (map && !entries())
        {
            return None;
        }
    }
    Some((class, map))
}

/// `new Map(items)`/`new Set(items)` of a [`quiet_class`].
pub(super) fn construct_quiet(rt: &mut Rt, class: Gc<Type>, map: bool, args: &[Value]) -> PyResult<Value> {
    let iterable = args.first().copied().unwrap_or(Value::UNDEFINED);
    abi::rooted(rt, 1, |rt, roots| {
        let object = new_collection(rt, class)?;
        roots.set(0, object);
        match Gc::<List>::exact(iterable) {
            // The accepted array's own elements, in order: what its pristine iterator gives.
            // An empty array leaves the table for the first insertion, as no iterable does.
            Some(items) if list::len(items) == 0 => {}
            Some(items) if !map => {
                let target = new_storage(rt, object)?;
                // SAFETY: `new_storage` gives the private table.
                let table = unsafe { guarded(&target) };
                let mut index = 0;
                while let Some(item) = list::item_at(items, index) {
                    let key = table.key(rt, item);
                    table.set(rt, target, key, key.value())?;
                    index += 1;
                }
            }
            _ => drop(if map { map_init(rt, object, iterable) } else { set_init(rt, object, iterable) }?),
        }
        Ok(object)
    })
}

/// Iterates an iterable, feeding each item to `each`.
fn for_each_item(rt: &mut Rt, iterable: Value, each: impl FnMut(&mut Rt, Value) -> PyResult<()>) -> PyResult<()> {
    if iterable.is_none() || iterable.is_undefined() {
        return Ok(());
    }
    let method = super::control::iterator_property(rt, iterable)?;
    super::control::for_each_value(rt, iterable, method, each)
}

// ---------------------------------------------------------------------------------------
// Map.
// ---------------------------------------------------------------------------------------

fn collection_new(rt: &mut Rt, _this: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let cls = args
        .first()
        .copied()
        .and_then(Gc::<Type>::downcast)
        .ok_or_else(|| type_error(rt, "expected a class as first argument to __new__"))?;
    new_collection(rt, cls)
}

pub(super) static MAP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(map_init)),
    MethodDef::method("get", NativeFn::JsOneArg(map_get)),
    MethodDef::method("set", NativeFn::JsTwoArgs(map_set)).with_trace(trace_map_set),
    MethodDef::method("has", NativeFn::JsOneArg(collection_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(collection_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(collection_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(map_values)),
    MethodDef::method("entries", NativeFn::JsNoArgs(collection_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(map_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(collection_entries)),
    MethodDef::method("__len__", NativeFn::NoArgs(size)),
    MethodDef::getter("size", size),
];

/// An exact Map or Set method with an allocation-free interpreter path.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum CollectionMethod {
    Get = 1,
    Set,
    Has,
    Delete,
    /// `Set.prototype.add`.
    Add,
}

impl CollectionMethod {
    pub(crate) fn plan(rt: &Rt, receiver: Gc<Type>, def: &'static MethodDef) -> Option<Self> {
        let methods = if Some(receiver) == type_rt(rt, &JS_MAP_TYPE) {
            MAP_METHODS
        } else if Some(receiver) == type_rt(rt, &JS_SET_TYPE) {
            SET_METHODS
        } else {
            return None;
        };
        if !methods.iter().any(|entry| core::ptr::eq(entry, def))
        {
            return None;
        }
        match def.name {
            "get" => Some(Self::Get),
            "set" => Some(Self::Set),
            "has" => Some(Self::Has),
            "delete" => Some(Self::Delete),
            "add" => Some(Self::Add),
            _ => None,
        }
    }

    /// [`Self::run`] where nothing has to be called, for the interpreter's fast variant:
    /// a key that needs no normalizing, hashing or comparison of contents
    /// ([`Key::leaf`]), a store that replaces a value or fills spare capacity, and a removal
    /// that does not compact. `None` leaves the operation, with nothing changed, for
    /// [`Self::run`].
    ///
    /// # Safety
    /// As [`Self::run`].
    #[inline(always)]
    pub(crate) unsafe fn run_leaf(self, rt: &Rt, receiver: Value, key: Value, value: Value) -> Option<Value> {
        // SAFETY: as in `run`.
        let storage = unsafe { instance::field_unchecked(receiver, STORAGE) };
        if storage.is_unbound() {
            return self.without_table();
        }
        let key = Key::leaf(key)?;
        // SAFETY: as in `run`.
        let table = unsafe { guarded(&storage) };
        match self {
            Self::Get => match table.get_leaf(key) {
                Some(Some(value)) => Some(value),
                Some(None) => Some(Value::UNDEFINED),
                None => None,
            },
            Self::Has => match table.has_leaf(key) {
                Some(found) => Some(Value::from_bool(found)),
                None => None,
            },
            Self::Set | Self::Add => {
                let value = if matches!(self, Self::Add) { key.value() } else { value };
                if key.value().is_heap() || value.is_heap() {
                    let owner = object_of(storage)?;
                    // SAFETY: the initialized table is rooted by the live receiver.
                    if unsafe { gc::Heap::needs_barrier(owner) } {
                        return None;
                    }
                }
                // SAFETY: no barrier is needed, tested just above with nothing run since.
                if unsafe { table.set_leaf(rt, key, value) } { Some(receiver) } else { None }
            }
            Self::Delete => table.delete_leaf(rt, key).map(Value::from_bool),
        }
    }

    /// The result on a collection that has no table yet, which holds no key; `None` leaves
    /// an insertion for the native body, which makes the table.
    #[inline(always)]
    const fn without_table(self) -> Option<Value> {
        match self {
            Self::Get => Some(Value::UNDEFINED),
            Self::Has | Self::Delete => Some(Value::FALSE),
            Self::Set | Self::Add => None,
        }
    }

    /// Runs without allocating or calling Python; `None` leaves the operation for the
    /// native body (lazy storage, key conversion, watched store, insertion or compaction).
    ///
    /// # Safety
    /// The receiver's exact Map or Set type is the one checked by [`Self::plan`].
    #[inline(always)]
    pub(crate) unsafe fn run(
        self,
        rt: &Rt,
        receiver: Value,
        key: Value,
        value: Value,
    ) -> Option<Value> {
        // SAFETY: both exact collection types have this field. Only `new_storage` populates it.
        let storage = unsafe { instance::field_unchecked(receiver, STORAGE) };
        if storage.is_unbound() {
            return self.without_table();
        }
        // SAFETY: non-UNBOUND storage in an exact Map was made by `new_storage`.
        let table = unsafe { guarded(&storage) };
        let key = table.key_fast(rt, key)?;
        match self {
            Self::Get => Some(table.get(rt, key).unwrap_or(Value::UNDEFINED)),
            Self::Set | Self::Add => {
                let value = if matches!(self, Self::Add) { key.value() } else { value };
                if value.is_heap() {
                    let owner = object_of(storage)?;
                    // SAFETY: the initialized table is rooted by the live receiver.
                    if unsafe { gc::Heap::needs_barrier(owner) } {
                        return None;
                    }
                }
                table.set_existing(rt, storage, key, value).then_some(receiver)
            }
            Self::Has => Some(Value::from_bool(table.has(rt, key))),
            Self::Delete => table.delete_noalloc(rt, key).ok().map(Value::from_bool),
        }
    }
}

/// The `add` (`set` of a `Map`) the constructor of `this` feeds its iterable's items to, read
/// once before the iteration: `None` for the builtin, which stores without a call.
///
/// # Errors
/// The lookup's; `TypeError` when the property is not callable.
fn adder(rt: &mut Rt, this: Value, map: bool) -> PyResult<Option<Value>> {
    let class = rt.type_of(this);
    let version = class.version.get();
    // An exact collection without own properties finds the method in its class, whose
    // version pins that namespace.
    let pinned = version != 0 && is_exact(rt, this) && super::native_expando::storage(rt, this).is_none();
    if pinned && super::control::builtin_adder_version(rt, map) == version {
        return Ok(None);
    }
    let (label, builtin) = if map { ("set", &MAP_METHODS[3]) } else { ("add", &SET_METHODS[2]) };
    let key = name(rt, label)?;
    // The class is its own prototype, so its namespace holds the method before any base.
    if pinned
        && dict::lookup_fast(rt, super::type_namespace(class), key)
            .flatten()
            .and_then(objects::descr::native_def)
            .is_some_and(|def| core::ptr::eq(def, builtin))
    {
        super::control::note_builtin_adder(rt, map, version);
        return Ok(None);
    }
    let method = get_prop(rt, this, key)?;
    if !is_callable(rt, method) {
        return Err(type_error(rt, if map { "Map constructor: 'set' is not a function" } else { "Set constructor: 'add' is not a function" }));
    }
    Ok(Some(method))
}

fn map_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    if iterable.is_none() || iterable.is_undefined() {
        existing(rt, this)?;
        return Ok(Value::NONE);
    }
    let target = storage(rt, this)?;
    abi::rooted(rt, 1, |rt, adder_root| {
        let adder = adder(rt, this, true)?;
        adder_root.set(0, adder.unwrap_or(Value::UNDEFINED));
        let put = |rt: &mut Rt, key: Value, value: Value| match adder {
            None => store(rt, target, key, value),
            Some(adder) => call_this(rt, adder, this, &[key, value]).map(drop),
        };
        for_each_item(rt, iterable, |rt, entry| {
            if let Some(items) = Gc::<List>::exact(entry) {
                if let (Some(key), Some(value)) = (list::item_at(items, 0), list::item_at(items, 1))
                    && !list::has_holes(items)
                {
                    return put(rt, key, value);
                }
                return abi::rooted(rt, 1, |rt, roots| {
                    roots.set(0, lookup_array_index(rt, items, 0)?.unwrap_or(Value::UNDEFINED));
                    let value = lookup_array_index(rt, items, 1)?.unwrap_or(Value::UNDEFINED);
                    put(rt, roots[0], value)
                });
            }
            let zero = int_value(0);
            let one = int_value(1);
            if Gc::<Dict>::downcast(entry).is_some() {
                return abi::rooted(rt, 1, |rt, roots| {
                    roots.set(0, get_elem(rt, entry, zero)?);
                    let value = get_elem(rt, entry, one)?;
                    put(rt, roots[0], value)
                });
            }
            let key = container::getitem(rt, entry, zero)?;
            let value = container::getitem(rt, entry, one)?;
            put(rt, key, value)
        })
    })?;
    Ok(Value::NONE)
}

/// Sets `key` to `value` in the table `target`.
fn store(rt: &mut Rt, target: Value, key: Value, value: Value) -> PyResult<()> {
    // SAFETY: every caller passes the table [`storage`] gave it.
    let table = unsafe { guarded(&target) };
    let key = table.key(rt, key);
    table.set(rt, target, key, value)
}

fn map_get(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let Some(target) = existing(rt, this)? else {
        return Ok(Value::UNDEFINED);
    };
    let table = table::of(&target);
    let key = table.key(rt, key);
    Ok(table.get(rt, key).unwrap_or(Value::UNDEFINED))
}

fn map_set(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    store(rt, target, key, value)?;
    Ok(this)
}

/// `set` from a trace where the recorder has no table to lower it on (the first insertion
/// makes it): an insertion runs no guest code.
fn trace_map_set(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let value = |index: usize| args.get(index).copied().unwrap_or(Value::UNDEFINED);
    names.is_none().then(|| map_set(rt, this, value(0), value(1)))
}

fn collection_has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let Some(target) = existing(rt, this)? else {
        return Ok(Value::FALSE);
    };
    let table = table::of(&target);
    let key = table.key(rt, key);
    Ok(Value::from_bool(table.has(rt, key)))
}

fn collection_delete(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let Some(target) = existing(rt, this)? else {
        return Ok(Value::FALSE);
    };
    let table = table::of(&target);
    let key = table.key(rt, key);
    Ok(Value::from_bool(table.delete(rt, target, key)))
}

fn collection_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if let Some(target) = existing(rt, this)? {
        table::of(&target).clear(rt, target);
    }
    Ok(Value::UNDEFINED)
}

/// `keys()`, and a `Set`'s `values()` and `__iter__`.
fn collection_keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Keys)
}

fn map_values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Values)
}

/// `entries()`, and a `Map`'s `__iter__`.
fn collection_entries(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, Pick::Entries)
}

fn map_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    for_each(rt, this, callback, this_arg, "Map.prototype.forEach callback is not a function")
}

/// `forEach(callback, thisArg)`: `callback(value, key, collection)` for each entry, including
/// entries added by the callback and excluding the ones it deletes first.
fn for_each(
    rt: &mut Rt,
    this: Value,
    callback: Value,
    this_arg: Value,
    not_callable: &'static str,
) -> PyResult<Value> {
    if !is_callable(rt, callback) {
        return Err(type_error(rt, not_callable));
    }
    let Some(target) = existing(rt, this)? else {
        return Ok(Value::UNDEFINED);
    };
    static KERNEL: CallbackKernel =
        CallbackKernel::new("internal:callback-collections", "collectionForEach");
    if let Some(kernel) = KERNEL.select(rt, callback, this_arg, table::of(&target).len())? {
        let step = kernel_native(rt, &FOR_EACH_STEP_KEY, &FOR_EACH_STEP)?;
        let cursor = alloc_iterator(rt, target, is_map(rt, this), Pick::Entries)?;
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, cursor);
            kernel.call(rt, &[this, callback, cursor, step])
        });
    }
    let callback = super::callback::Callback::new(rt, callback, this_arg)?;
    let mut cursor = Cursor::default();
    while let Some((key, value)) = table::of(&target).next(rt, target, &mut cursor) {
        callback.call(rt, &[value, key, this])?;
    }
    Ok(Value::UNDEFINED)
}

// This leaf fills one private, dense scratch pair for the entire bytecode loop. Neither
// cursor nor pair goes to the guest callback, even when the key or value is undefined.
static FOR_EACH_STEP_KEY: StateKey = StateKey::new("js.collectionForEachStep");
static FOR_EACH_STEP: MethodDef =
    MethodDef::method("collectionForEachStep", NativeFn::JsTwoArgs(for_each_step)).with_sig(&NativeSig {
        entry: for_each_step_typed as *const (),
        thread: true,
        args: &[SigArg::Value, SigArg::Value],
        ret: SigRet::Value,
        effects: SigEffects::WRITES.union(SigEffects::THROWS).union(SigEffects::ALLOCATES),
    }).as_intrinsic(objects::Intrinsic::CollectionForEachStep);

fn for_each_step(rt: &mut Rt, _: Value, cursor: Value, pair: Value) -> PyResult<Value> {
    let iterator = iterator_of(rt, cursor)?;
    let pair = Gc::<List>::exact(pair)
        .filter(|list| list::len(*list) == 2)
        .ok_or_else(|| type_error(rt, "Expected an internal collection entry pair"))?;
    let Some((key, value)) = iterator.next_entry(rt) else {
        return Ok(Value::FALSE);
    };
    // SAFETY: both slots are present and no callback runs between the length check and stores.
    unsafe {
        list::set_item_unchecked(rt, pair, 0, key);
        list::set_item_unchecked(rt, pair, 1, value);
    }
    Ok(Value::TRUE)
}

extern "C" fn for_each_step_typed(th: *mut Thread, cursor: Value, pair: Value) -> Value {
    // SAFETY: compiled calls pass the running VM thread.
    let vm = unsafe { &mut *VmThread::from_thread_ptr(th) };
    for_each_step(&mut vm.rt, Value::NONE, cursor, pair).unwrap_or(Value::ERR)
}

fn size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let count = len(rt, this)?;
    Ok(int_value(i64::try_from(count).unwrap_or(i64::MAX)))
}

// ---------------------------------------------------------------------------------------
// Set.
// ---------------------------------------------------------------------------------------

pub(super) static SET_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(set_init)),
    MethodDef::method("add", NativeFn::JsOneArg(set_add)).with_trace(trace_set_add),
    MethodDef::method("has", NativeFn::JsOneArg(collection_has)),
    MethodDef::method("delete", NativeFn::JsOneArg(collection_delete)),
    MethodDef::method("clear", NativeFn::JsNoArgs(collection_clear)),
    MethodDef::method("keys", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("values", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("entries", NativeFn::JsNoArgs(collection_entries)),
    MethodDef::method("forEach", NativeFn::JsTwoArgs(set_for_each)),
    MethodDef::method("__iter__", NativeFn::JsNoArgs(collection_keys)),
    MethodDef::method("__len__", NativeFn::NoArgs(size)),
    MethodDef::getter("size", size),
];

fn set_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    if iterable.is_none() || iterable.is_undefined() {
        existing(rt, this)?;
        return Ok(Value::NONE);
    }
    let target = storage(rt, this)?;
    abi::rooted(rt, 1, |rt, adder_root| {
        let adder = adder(rt, this, false)?;
        adder_root.set(0, adder.unwrap_or(Value::UNDEFINED));
        for_each_item(rt, iterable, |rt, item| match adder {
            None => {
                let table = table::of(&target);
                let key = table.key(rt, item);
                table.set(rt, target, key, key.value())
            }
            Some(adder) => call_this(rt, adder, this, &[item]).map(drop),
        })
    })?;
    Ok(Value::NONE)
}

fn set_add(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    // SAFETY: `storage` gives the private table.
    let table = unsafe { guarded(&target) };
    let key = table.key(rt, key);
    table.set(rt, target, key, key.value())?;
    Ok(this)
}

/// `add` from a trace, as [`trace_map_set`].
fn trace_set_add(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    names.is_none().then(|| set_add(rt, this, args.first().copied().unwrap_or(Value::UNDEFINED)))
}

fn set_for_each(rt: &mut Rt, this: Value, callback: Value, this_arg: Value) -> PyResult<Value> {
    for_each(rt, this, callback, this_arg, "Set.prototype.forEach callback is not a function")
}

// ---------------------------------------------------------------------------------------
// Iterators.
// ---------------------------------------------------------------------------------------

/// What an iterator yields per entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Pick {
    /// The key (a `Set`'s member).
    Keys,
    /// The value (a `Set`'s member).
    Values,
    /// A fresh `[key, value]` array.
    Entries,
}

/// Fields of a live `Map`/`Set` iterator, an instance of its class with no inline slots: it
/// sees entries added before it reaches them and skips deleted ones; once exhausted it stays
/// done. Its cursor is the table position, sequence number and epoch of [`Cursor::parts`].
///
/// The table it walks, `None` once it is exhausted.
pub const ITER_TABLE: u32 = 0;
/// The cursor's entry position (an int).
pub const ITER_POS: u32 = 1;
/// The cursor's sequence number: one more than the last entry's passed (an int).
pub const ITER_SEQ: u32 = 2;
/// The table epoch the position is valid in (an int).
pub const ITER_EPOCH: u32 = 3;
/// What it yields, a [`Pick`] (an int).
pub const ITER_PICK: u32 = 4;
/// The items it has yielded (an int).
pub const ITER_STEPS: u32 = 5;
const ITER_FIELDS: u16 = 6;

pub(super) static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_dunder_next)),
    MethodDef::method("next", NativeFn::JsNoArgs(iterator_next)),
];


pub(super) fn new_iterator(rt: &mut Rt, this: Value, pick: Pick) -> PyResult<Value> {
    let target = storage(rt, this)?;
    alloc_iterator(rt, target, is_map(rt, this), pick)
}

/// A fresh iterator over the table `table` of a `Map` (`map`) or `Set`.
fn alloc_iterator(rt: &mut Rt, table: Value, map: bool, pick: Pick) -> PyResult<Value> {
    let ty = private_type(rt, if map { &MAP_ITERATOR_TYPE } else { &SET_ITERATOR_TYPE })?;
    let cursor = table::of(&table).start();
    let iterator = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, table);
        instance::new(rt, ty)
    })?;
    instance::set_field(rt, iterator, ITER_TABLE, table);
    let it = Iter(iterator);
    it.store(cursor);
    it.set_word(ITER_PICK, int_value(pick as i64));
    it.set_word(ITER_STEPS, int_value(0));
    Ok(iterator)
}

/// A `Map`/`Set` iterator ([`is_iterator`]), its fields read and written in place: an
/// instance of its class, which has [`ITER_FIELDS`] fields.
#[derive(Clone, Copy)]
struct Iter(Value);

impl Iter {
    /// `value` as a `Map`/`Set` iterator, when it is one.
    fn of(rt: &Rt, value: Value) -> Option<Self> {
        is_iterator(rt, value).then_some(Self(value))
    }

    fn word(self, field: u32) -> Value {
        // SAFETY: an iterator's class has `ITER_FIELDS` fields (`Self` holds only iterators).
        unsafe { instance::field_unchecked(self.0, field) }
    }

    /// Stores an immediate in field `field`: no barrier is needed.
    fn set_word(self, field: u32, value: Value) {
        // SAFETY: as in `word`; every caller stores an int, a float or `None`.
        unsafe { instance::set_immediate_field_unchecked(self.0, field, value) }
    }

    /// The table it walks, `None` once it is done.
    fn table(self) -> Value {
        self.word(ITER_TABLE)
    }

    fn cursor(self) -> Cursor {
        let word = |field| self.word(field).as_int().max(0) as u64;
        Cursor::from_parts(word(ITER_POS) as usize, word(ITER_SEQ), word(ITER_EPOCH))
    }

    fn store(self, cursor: Cursor) {
        let (pos, seq, epoch) = cursor.parts();
        self.set_word(ITER_POS, int_value(pos as i64));
        self.set_word(ITER_SEQ, int_value(seq as i64));
        self.set_word(ITER_EPOCH, int_value(epoch as i64));
    }

    fn pick(self) -> Pick {
        match self.word(ITER_PICK).as_int() {
            0 => Pick::Keys,
            1 => Pick::Values,
            _ => Pick::Entries,
        }
    }

    fn steps(self) -> i64 {
        self.word(ITER_STEPS).as_int()
    }

    /// Records a step past an entry to `cursor`, the `steps`-th item.
    fn advance(self, cursor: Cursor, steps: i64) {
        self.store(cursor);
        self.set_word(ITER_STEPS, int_value(steps));
    }

    /// The entry it passes next, advancing it; `None`, marking it done, at the end.
    fn next_entry(self, rt: &mut Rt) -> Option<(Value, Value)> {
        let table = self.table();
        if table.is_none() {
            return None;
        }
        let mut cursor = self.cursor();
        let Some(entry) = table::of(&table).next(rt, table, &mut cursor) else {
            self.set_word(ITER_TABLE, Value::NONE);
            return None;
        };
        self.advance(cursor, self.steps() + 1);
        Some(entry)
    }
}

/// `this` when it is a `Map`/`Set` iterator, else the `TypeError` of a foreign receiver.
fn iterator_of(rt: &mut Rt, this: Value) -> PyResult<Iter> {
    Iter::of(rt, this).ok_or_else(|| type_error(rt, "not a Map or Set iterator"))
}

fn iterator_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iterator_of(rt, this).map(|it| it.0)
}

/// Try one nonallocating entry step. Misses (including holes, compaction and the end)
/// do not advance the cursor: normal `iterator_step` reconciles it against the live table.
pub(super) fn next_entry_pair(rt: &Rt, this: Value) -> Option<(Value, Value)> {
    let it = Iter::of(rt, this).filter(|it| it.pick() == Pick::Entries)?;
    let table = it.table();
    if table.is_none() {
        return None;
    }
    let mut cursor = it.cursor();
    let pair = table::of(&table).pair_step(&mut cursor)?;
    it.advance(cursor, it.steps() + 1);
    Some(pair)
}

/// The item of the entry `(key, value)` an iterator yielding `pick` passed.
fn item(rt: &mut Rt, pick: Pick, (key, value): (Value, Value)) -> PyResult<Value> {
    match pick {
        Pick::Keys => Ok(key),
        Pick::Values => Ok(value),
        Pick::Entries => list::from_slice(rt, &[key, value]),
    }
}

/// The iterator's next item, `None` once exhausted.
fn iterator_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let it = iterator_of(rt, this)?;
    match it.next_entry(rt) {
        Some(entry) => item(rt, it.pick(), entry).map(Some),
        None => Ok(None),
    }
}

fn iterator_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match iterator_step(rt, this)? {
        Some(item) => Ok(item),
        None => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
    }
}

/// JS `next()`: a `{ value, done }` result.
pub(super) fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let item = iterator_step(rt, this)?;
    super::iterator_result(rt, item.unwrap_or(Value::UNDEFINED), item.is_none())
}

/// What a `Map`/`Set` iterator has left to yield, read from a copy so the iterator does not
/// advance (Node's `previewEntries(iterator, true)`): `[items, isKeyValue]`, the items of an
/// `entries()` iterator being `[key, value]` pairs; `None` for any other value.
///
/// # Errors
/// Allocation failure.
pub(super) fn preview_entries(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    let Some(it) = Iter::of(rt, value) else {
        return Ok(None);
    };
    let pick = it.pick();
    let ty = rt.type_of(value);
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(3, value);
        let copy = instance::new(rt, ty)?;
        roots.set(0, copy);
        for field in [ITER_TABLE, ITER_POS, ITER_SEQ, ITER_EPOCH, ITER_PICK, ITER_STEPS] {
            let word = instance::field(rt, roots[3], field);
            instance::set_field(rt, copy, field, word);
        }
        let items = list::with_capacity(rt, 0)?;
        roots.set(1, items.value(rt));
        while let Some(item) = iterator_step(rt, roots[0])? {
            roots.set(2, item);
            list::append(rt, items, item)?;
        }
        let key_value = Value::from_bool(matches!(pick, Pick::Entries));
        list::from_slice(rt, &[items.value(rt), key_value]).map(Some)
    })
}

/// Appends to the array `target` what a spread of the `Map` (`map`) or `Set` `source` whose
/// iteration runs no code ([`drain_plain`]) appends: a small `Set`'s members as one sized
/// extension, since appending cannot change the table.
///
/// # Errors
/// Allocation failure.
pub(super) fn spread_plain(rt: &mut Rt, source: Value, map: bool, target: Gc<List>) -> PyResult<()> {
    if !map {
        let Some(table) = existing(rt, source)? else {
            return Ok(());
        };
        // On the native stack, which the collector scans; the table keeps them alive too.
        let mut keys = [const { core::mem::MaybeUninit::<Value>::uninit() }; 8];
        // SAFETY: `existing` gives the private table.
        if let Some(keys) = unsafe { guarded(&table) }.copy_keys(&mut keys) {
            return list::extend_from_slice(rt, target, keys);
        }
    }
    drain_plain(rt, source, map, |rt, value| list::append(rt, target, value))
}

/// Visits what a loop draining the native binding of a fresh iterator of the `Map` (`map`:
/// its `[key, value]` entries) or `Set` (its values) `source` visits, stepping a cursor over
/// its table instead: it follows the same live entries, additions and deletions `visit` makes
/// included. The iterator, which nothing could see before, is made only when `visit` fails:
/// at the position reached, to be closed as the binding's would be before the error rethrows.
///
/// # Errors
/// Allocation failure; `visit`'s error.
pub(super) fn drain_plain(
    rt: &mut Rt,
    source: Value,
    map: bool,
    mut visit: impl FnMut(&mut Rt, Value) -> PyResult<()>,
) -> PyResult<()> {
    let Some(table) = existing(rt, source)? else {
        return Ok(());
    };
    let pick = if map { Pick::Entries } else { Pick::Values };
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, table);
        let mut cursor = table::of(&table).start();
        let mut steps = 0;
        while let Some(entry) = table::of(&table).next(rt, table, &mut cursor) {
            steps += 1;
            let item = item(rt, pick, entry)?;
            roots.set(1, item);
            if visit(rt, item).is_err() {
                roots.set(1, rt.take_exception());
                if let Ok(iterator) = alloc_iterator(rt, table, map, pick) {
                    Iter(iterator).advance(cursor, steps);
                    let _ = super::control::iterator_close_source(rt, iterator);
                }
                rt.clear_exception();
                return Err(rt.raise_value(roots[1]));
            }
        }
        Ok(())
    })
}

/// Visits the items the `Map`/`Set` iterator `iterator` still yields, as a loop draining its
/// native binding does, with `visit` running no guest code (a spread's append): its cursor
/// steps in a local and the iterator's fields are written once, at the end, or before it is
/// closed when `visit` fails. A step's own failure (allocating an entry row) leaves the
/// iterator where that step left it, as the binding's step would.
///
/// # Errors
/// Allocation failure; `visit`'s error.
pub(super) fn drain_iterator(
    rt: &mut Rt,
    iterator: Value,
    mut visit: impl FnMut(&mut Rt, Value) -> PyResult<()>,
) -> PyResult<()> {
    let it = iterator_of(rt, iterator)?;
    let table = it.table();
    if table.is_none() {
        return Ok(());
    }
    let pick = it.pick();
    abi::rooted(rt, 2, |rt, roots| {
        // The iterator holds the table.
        roots.set(0, iterator);
        let mut cursor = it.cursor();
        let mut steps = it.steps();
        while let Some(entry) = table::of(&table).next(rt, table, &mut cursor) {
            steps += 1;
            let item = item(rt, pick, entry).inspect_err(|_| it.advance(cursor, steps))?;
            roots.set(1, item);
            if visit(rt, item).is_err() {
                it.advance(cursor, steps);
                roots.set(1, rt.take_exception());
                let _ = super::control::iterator_close_source(rt, iterator);
                rt.clear_exception();
                return Err(rt.raise_value(roots[1]));
            }
        }
        it.set_word(ITER_STEPS, int_value(steps));
        it.set_word(ITER_TABLE, Value::NONE);
        Ok(())
    })
}

/// The items the `Map`/`Set` iterator `it` (or the native binding stepping one) has yielded,
/// `None` for any other value: one more per item, unchanged by the step that ends it.
/// Loop-progress heuristics read it.
pub fn table_iterator_steps(rt: &Rt, it: Value) -> Option<usize> {
    let it = super::control::native_binding(rt, it).map_or(it, |(_, source)| source);
    Iter::of(rt, it).map(|it| it.steps().max(0) as usize)
}

/// The items the `Map`/`Set` iterator `it` (or the native binding stepping one) will still
/// yield unless its table changes (no step runs guest code), 0 once it is done; `None` for any
/// other value, or when only a walk over the holes ahead of it could tell.
pub fn table_iterator_left(rt: &Rt, it: Value) -> Option<usize> {
    let it = super::control::native_binding(rt, it).map_or(it, |(_, source)| source);
    let it = Iter::of(rt, it)?;
    let table = it.table();
    if table.is_none() {
        return Some(0);
    }
    table::of(&table).left(it.cursor())
}

/// Whether `value` is a JS `Map`.
pub fn is_map(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_MAP_TYPE)
}

/// Whether `value` is a JS `Set`.
pub fn is_set(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_SET_TYPE)
}

/// The entry of a `Map`/`Set` at `cursor` (`(key, value)`; a `Set` reports each member as
/// both), advancing it; entries added or deleted between calls are seen as iteration does.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`.
pub fn next_entry(rt: &mut Rt, collection: Value, cursor: &mut Cursor) -> PyResult<Option<(Value, Value)>> {
    let Some(target) = existing(rt, collection)? else {
        return Ok(None);
    };
    Ok(table::of(&target).next(rt, target, cursor))
}

/// The number of entries of a `Map`/`Set`.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`.
pub fn len(rt: &mut Rt, collection: Value) -> PyResult<usize> {
    Ok(existing(rt, collection)?.map_or(0, |target| table::of(&target).len()))
}

/// The table of the `Map`/`Set` `collection`, made when it has none yet.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`; allocation failure of the table.
pub(super) fn table_of(rt: &mut Rt, collection: Value) -> PyResult<Value> {
    storage(rt, collection)
}

/// The `size` of an exact `Map` or `Set` read without the getter call, for the interpreter's
/// cached `size` reads (`js_cache`'s `Plan::NativeGetter`); `None` for any other receiver.
#[inline]
pub fn quick_size(rt: &Rt, this: Value) -> Option<Value> {
    let storage = trace_field(rt, this, true).or_else(|| trace_field(rt, this, false))?;
    let Some(table) = native::get::<Table>(&storage) else {
        return storage.is_unbound().then_some(int_value(0));
    };
    int_value(i64::try_from(table.len()).ok()?).into()
}

// The trace operations share the interpreter's tables and key normalization; they decline
// only a key whose normalization would need a fallible bigint conversion.
// A subclass instance (`class LRU extends Map`) qualifies too: its type has a version a trace
// guards exactly, and the inherited builtins work on the same table field.
pub(super) fn trace_storage(rt: &Rt, this: Value, map: bool) -> Option<Value> {
    trace_field(rt, this, map).filter(|storage| native::get::<Table>(storage).is_some())
}

/// The exact class of `this` when it is a `Map` (`map`) or `Set` a trace can guard that has
/// no table yet: every lookup in it misses and its size is 0, which a trace decides from
/// the class and the unbound table field alone.
pub(super) fn trace_absent(rt: &Rt, this: Value, map: bool) -> Option<Gc<Type>> {
    (this.is_obj() && trace_field(rt, this, map)?.is_unbound()).then(|| rt.type_of(this))
}

/// The table field of `this` when it is a `Map` (`map`) or `Set` a trace can guard: its
/// table, or `UNBOUND` before the first insertion.
fn trace_field(rt: &Rt, this: Value, map: bool) -> Option<Value> {
    let key = if map { &JS_MAP_TYPE } else { &JS_SET_TYPE };
    let base = type_rt(rt, key)?;
    let ty = rt.type_of(this);
    if ty == base {
        // SAFETY: the exact collection type has a trailing storage field.
        Some(unsafe { instance::field_unchecked(this, STORAGE) })
    } else if ty.version.get() != 0 && mro::is_subtype(ty, base) {
        Some(instance::field(rt, this, STORAGE))
    } else {
        None
    }
}

pub(super) fn trace_empty(rt: &Rt, this: Value, map: bool) -> bool {
    trace_storage(rt, this, map).is_some_and(|storage| table::of(&storage).len() == 0)
}

/// Compare two collections of the same exact builtin class through their internal slots.
pub(super) fn deep_equal(
    rt: &Rt, a: Value, b: Value, child: impl FnMut(Value, Value) -> Option<bool>,
) -> Option<bool> {
    let ty = rt.type_of(a);
    if ty != rt.type_of(b) {
        return None;
    }
    let map = Some(ty) == type_rt(rt, &JS_MAP_TYPE);
    if !map && Some(ty) != type_rt(rt, &JS_SET_TYPE) {
        return None;
    }
    match (exact_storage(rt, a), exact_storage(rt, b)) {
        (Some(left), Some(right)) => table::of(&left).deep_equal(rt, table::of(&right), map, child),
        // A collection without a table is empty.
        (None, None) => Some(true),
        (Some(one), None) | (None, Some(one)) => Some(table::of(&one).len() == 0),
    }
}

/// The observed result of a Map/Set identity probe and the offsets needed to run it in IR.
pub struct CollectionProbe {
    /// Offsets of the mask, slot pointer and entry pointer in the storage object.
    pub table_layout: [i64; 3],
    /// Entry stride and offsets of its key, value and hash.
    pub entry_layout: [i64; 4],
    /// Multiplier and right shift used to mix the hash.
    pub hash_mix: (i64, i64),
    /// What a word-sized `BigInt` key `w` XORs into its unmixed hash
    /// `w + (w >> 63) * multiplier` (wrapping), which keeps its hashes apart from the ints'.
    pub bigint_domain: i64,
    /// Whether the probe finds the key, rather than an empty bucket. For a `BigInt` key the
    /// probe is decided by hash: the first entry with the key's hash holds the key.
    pub hit: bool,
}

pub(super) fn trace_collection_probe(
    rt: &Rt,
    this: Value,
    map: bool,
    key: Value,
) -> Option<CollectionProbe> {
    let mut by_hash = false;
    if let Some(text) = Gc::<Str>::exact(key) {
        // A fresh string is better served by the helper, which fills its hash cache.
        string::cached_hash(text)?;
    } else if key.is_float() {
        // A float that stays a float key: a finite, nonintegral number, which `Key::new`
        // keeps as it is; or an integral one in the immediate int range, the int key the
        // trace converts it to.
        let number = key.as_f64();
        if !(number.is_finite() && number.fract() != 0.0 || Key::normalize_fast(key)?.is_int()) {
            return None;
        }
    } else if let Some(object) = int::js_object(key) {
        // A word-sized BigInt, which the trace unboxes and hashes; a distinct equal BigInt
        // is the same key, so the trace compares the value of the first same-hash entry.
        i64::try_from(object.inline()?).ok()?;
        by_hash = true;
    } else if !(key.is_int()
        || key.is_dict()
        || key.is_list()
        || key.is_tuple()
        || key.is_func()
        || key.is_obj() && Gc::<int::BigInt>::downcast(key).is_none())
    {
        // Only tags for which hashing the boxed bits is correct without reading a payload,
        // and `obj` keys outside the integer family (class instances, symbols, functions),
        // which the trace tells from a `BigInt` by their header's immutable kind.
        return None;
    }
    let storage = trace_storage(rt, this, map)?;
    let target = table::of(&storage);
    let key = Key::fast(rt, key)?;
    let hit = if by_hash { target.trace_hash_hit(key)? } else { target.trace_identity_hit(key)? };
    // `native::alloc` aligns the payload after the header. Its offset is the same in
    // every table allocation because Table needs no greater alignment than Native.
    const { assert!(align_of::<Table>() <= align_of::<native::Native>()) };
    Some(CollectionProbe {
        table_layout: target.trace_layout(storage),
        entry_layout: table::TRACE_ENTRY_LAYOUT,
        hash_mix: (table::HASH_MULTIPLIER, table::HASH_SHIFT),
        bigint_domain: table::BIGINT_HASH_DOMAIN as i64,
        hit,
    })
}

/// The key of the entry an exact `Map` (`map`) or `Set` `this` hints (its last helper or
/// interpreter lookup or insertion) when that key is a string equal to the string `key`: a
/// trace can then read that entry ([`TABLE_HINT_POS_OFFSET`]) after comparing the two by
/// content, without hashing a query built afresh for each lookup.
pub(super) fn trace_hinted_text(rt: &Rt, this: Value, map: bool, key: Value) -> Option<Value> {
    let text = Gc::<Str>::exact(key)?;
    let storage = trace_storage(rt, this, map)?;
    let stored = table::of(&storage).hinted_key()?;
    string::eq(Gc::<Str>::exact(stored)?, text).then_some(stored)
}

/// The hint's entry position of a guarded private table (a `u32`), as a byte offset from its
/// GC header; [`TABLE_NO_HINT`] when it names no entry.
pub(super) const TABLE_HINT_POS_OFFSET: i64 = Table::HINT_POS_OFFSET;

/// The hint position naming no entry.
pub(super) const TABLE_NO_HINT: u32 = table::EMPTY;

pub(super) fn trace_key_supported(key: Value) -> bool {
    Key::normalize_fast(key).is_some()
}

pub(super) fn trace_probe(rt: &Rt, storage: Value, key: Value) -> Option<Option<Value>> {
    let table = table::of(&storage);
    table.key_fast(rt, key).map(|key| table.get(rt, key))
}

pub(super) fn trace_store(
    rt: &mut Rt,
    storage: Value,
    key: Value,
    value: Option<Value>,
) -> Option<PyResult<()>> {
    let table = table::of(&storage);
    let key = table.key_fast(rt, key)?;
    let value = value.unwrap_or(key.value());
    Some(table.set(rt, storage, key, value))
}

// The guarded trace operations: the trace proved the receiver's exact class and its storage's
// table class ([`trace_classes`]), so they only normalize the key and touch the table. Each
// stays out of line: inlined, it would widen the prologue of the trace's collection dispatch
// (`JsLeaf::run_on_table`) for every operation.

/// The exact class of `this` and the private table class of its storage, the two classes a
/// trace guards before it runs a collection operation on the table directly; `None` unless
/// `this` is an exact `Map` (`map`) or `Set` whose table exists.
pub(super) fn trace_classes(rt: &Rt, this: Value, map: bool) -> Option<(Gc<Type>, Gc<Type>)> {
    trace_storage(rt, this, map)?;
    Some((rt.type_of(this), type_rt(rt, &TABLE_TYPE)?))
}

/// The exact class of the `Map`/`Set` iterator `this`, which a trace guards before stepping it
/// directly.
pub(super) fn trace_iterator_class(rt: &Rt, this: Value) -> Option<Gc<Type>> {
    is_iterator(rt, this).then(|| rt.type_of(this))
}

/// What the next step of a `Map`/`Set` iterator does, for a trace that takes it in IR.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TableStep {
    /// It yields the live entry at its position.
    Item,
    /// Its position is past the last entry: it ends (and drops its table).
    End,
    /// It is already done.
    Done,
}

/// The exact class, pick and next step of the `Map`/`Set` iterator `this` when a trace can
/// take that step in IR: its fields at the fixed offsets of a class without inline slots,
/// and its cursor valid in its table's epoch, standing on a live entry or past the last one.
/// `None` otherwise (a hole or a compacted table needs the interpreter's step).
pub(super) fn trace_table_step(rt: &Rt, this: Value) -> Option<(Gc<Type>, Pick, TableStep)> {
    let it = Iter::of(rt, this)?;
    let class = rt.type_of(this);
    if trace_iterator_type(rt, type_rt(rt, &MAP_ITERATOR_TYPE) == Some(class)) != Some(class) {
        return None;
    }
    let pick = it.pick();
    let table = it.table();
    if table.is_none() {
        return Some((class, pick, TableStep::Done));
    }
    let step = table::of(&table).trace_position(it.cursor())?;
    Some((class, pick, if step { TableStep::Item } else { TableStep::End }))
}

/// Entry stride and offsets of the key, value and hash words of an entry, from
/// [`TABLE_ENTRIES_OFFSET`]'s buffer address plus the position times the stride.
pub(super) const TRACE_ENTRY_LAYOUT: [i64; 4] = table::TRACE_ENTRY_LAYOUT;

/// Offset of an entry's sequence number word (`u64`) in [`TRACE_ENTRY_LAYOUT`]'s terms.
pub(super) const TRACE_ENTRY_SEQ_OFFSET: i64 = table::TRACE_ENTRY_SEQ_OFFSET;

/// The entry count (holes included) of a guarded private table, as a byte offset from its
/// GC header: a cursor position at or past it ends the walk.
pub(super) const TABLE_COUNT_OFFSET: i64 = Table::COUNT_OFFSET;

/// The `u64` epoch of a guarded private table, as a byte offset from its GC header: a
/// cursor's position is valid while it equals the cursor's epoch.
pub(super) const TABLE_EPOCH_OFFSET: i64 = Table::EPOCH_OFFSET;

/// The live count of a guarded private table, as a byte offset from its GC header.
pub(super) const TABLE_LIVE_OFFSET: i64 = Table::LIVE_OFFSET;

/// The head position of a guarded private table (the first live entry's while any is live),
/// as a byte offset from its GC header.
pub(super) const TABLE_HEAD_OFFSET: i64 = Table::HEAD_OFFSET;

/// The entry buffer address of a guarded private table, as a byte offset from its GC header.
pub(super) const TABLE_ENTRIES_OFFSET: i64 = Table::ENTRIES_OFFSET;

/// The table of `storage`.
///
/// # Safety
/// `storage` is an object of the private table class, which only [`new_storage`]
/// instantiates.
unsafe fn guarded(storage: &Value) -> &Table {
    // SAFETY: caller contract.
    unsafe { native::get_unchecked::<Table>(storage) }
}

/// [`trace_probe`] of a guarded table.
///
/// # Safety
/// As [`guarded`].
#[inline(never)]
pub(super) unsafe fn guarded_probe(rt: &Rt, storage: Value, key: Value) -> Option<Option<Value>> {
    // SAFETY: caller contract.
    let table = unsafe { guarded(&storage) };
    let key = table.key_fast(rt, key)?;
    Some(table.get(rt, key))
}

/// [`trace_store`] into a guarded table.
///
/// # Safety
/// As [`guarded`].
#[inline(never)]
pub(super) unsafe fn guarded_store(
    rt: &mut Rt,
    storage: Value,
    key: Value,
    value: Option<Value>,
) -> Option<PyResult<()>> {
    // SAFETY: caller contract.
    let table = unsafe { guarded(&storage) };
    let key = table.key_fast(rt, key)?;
    let value = value.unwrap_or(key.value());
    Some(table.set(rt, storage, key, value))
}

/// One counter step of a guarded table at `key` ([`table::Table::increment`]): the new
/// count; `None`, with nothing changed, for a key [`table::Table::key_fast`] cannot take,
/// a present value that is not an int or a count past the int range.
///
/// # Safety
/// As [`guarded`].
#[inline(never)]
pub(super) unsafe fn guarded_increment(rt: &mut Rt, storage: Value, key: Value) -> Option<PyResult<Value>> {
    // SAFETY: caller contract.
    let table = unsafe { guarded(&storage) };
    let key = table.key_fast(rt, key)?;
    table.increment(rt, storage, key)
}

/// Deletes the oldest entry of a guarded table ([`table::Table::delete_front`]): what
/// `delete` of the key a fresh iterator's first step yields does, for a trace that read that
/// key and changed nothing since. `false` for an empty table.
///
/// # Safety
/// `storage` is a guarded collection table.
pub unsafe fn trace_table_delete_front(rt: &mut Rt, storage: Value) -> bool {
    // SAFETY: caller contract.
    unsafe { guarded(&storage) }.delete_front(rt, storage)
}

/// Append a normalized key after a trace's SameValueZero miss, without probing again.
///
/// # Safety
/// `storage` is a guarded collection table; `bucket` is the complement of its
/// terminating empty slot for `key` with `hash`. No table mutation intervened.
pub unsafe fn trace_table_append(
    rt: &mut Rt, storage: Value, key: Value, value: Value, hash: u64, bucket: i64,
) -> PyResult<()> {
    // SAFETY: caller guarded the table class.
    unsafe { guarded(&storage) }.append_probed(rt, storage, key, hash, value, (!bucket) as usize)
}

/// Delete the entry at a trace's SameValueZero hit, maintaining cursors and GC accounting.
///
/// # Safety
/// `storage` is a guarded collection table; `slot` is the live bucket from the
/// probe. No table mutation intervened.
pub unsafe fn trace_table_delete(rt: &mut Rt, storage: Value, slot: usize) {
    // SAFETY: caller guarded the table class.
    unsafe { guarded(&storage) }.delete_probed(rt, storage, slot)
}

/// Deletes `key` from a guarded table: whether it was present.
///
/// # Safety
/// As [`guarded`].
#[inline(never)]
pub(super) unsafe fn guarded_delete(rt: &mut Rt, storage: Value, key: Value) -> Option<bool> {
    // SAFETY: caller contract.
    let table = unsafe { guarded(&storage) };
    let key = table.key_fast(rt, key)?;
    Some(table.delete(rt, storage, key))
}

/// A fresh iterator over the table `storage` (of a trace's guarded receiver) of a `Map`
/// (`map`) or `Set`.
pub(super) fn trace_iterator(rt: &mut Rt, storage: Value, map: bool, pick: Pick) -> PyResult<Value> {
    alloc_iterator(rt, storage, map, pick)
}
