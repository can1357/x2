//! JS `Map` and `Set`.
//!
//! `Map` and `Set` are static classes whose instances keep a [`table::Table`] in trailing
//! field 0 (`Set` maps each member to itself): keys meet by SameValueZero without calling
//! Python, and `forEach` and the native `MapIterator`/`SetIterator` follow mutation made
//! while they run. `Symbol.iterator` (the `entries`/`values` descriptor) and `__iter__` make
//! `for…of`, spread and Python iteration work; the iterators are their own `Symbol.iterator`.

mod table;

use std::cell::Cell;

use abi::{Thread, Value};
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::typeobj::{IterNextFn, Type};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects,
    SigRet, TypeFlags, container, instance, int, mro, object_of, typeops,
};

pub use table::Cursor;
use table::{Key, Table};

use super::ops_helpers::{get_elem, lookup_array_index};
use super::selfhosted::{CallbackKernel, kernel_native};
use super::{
    JS_MAP_TYPE, JS_SET_TYPE, int_value, is_callable, is_js_instance, name, new_str,
    registered, type_error, type_rt,
};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// The storage field of `Map`/`Set`.
pub(super) const STORAGE: u32 = 0;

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
    let ty = create(rt, &typeops::StaticTypeSpec {
        name,
        module: "js",
        doc: None,
        layout: native::layout(0),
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
    if method != super::state_rt(rt, original) {
        return None;
    }
    Some(new_iterator(rt, value, if map { Pick::Entries } else { Pick::Values }))
}

/// Whether `value` is a native `Map`/`Set` iterator, stepped without its JS `next`.
pub(super) fn is_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj()
        && [&MAP_ITERATOR_TYPE, &SET_ITERATOR_TYPE]
            .into_iter()
            .any(|key| type_rt(rt, key) == Some(rt.type_of(value)))
}

/// The table of a `Map`/`Set`, created on first use.
#[inline]
fn storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // An exact collection needs no subtype walk.
    if let Some(existing) = exact_storage(rt, this) {
        return Ok(existing);
    }
    storage_slow(rt, this)
}

/// The existing table of an exact `Map` or `Set`.
#[inline]
fn exact_storage(rt: &Rt, this: Value) -> Option<Value> {
    if !this.is_obj() {
        return None;
    }
    let ty = Some(rt.type_of(this));
    if ty != type_rt(rt, &JS_MAP_TYPE) && ty != type_rt(rt, &JS_SET_TYPE) {
        return None;
    }
    // SAFETY: the exact collection types have a trailing storage field. Only
    // `new_storage` writes it, so an initialized field necessarily holds a Table.
    let storage = unsafe { instance::field_unchecked(this, STORAGE) };
    (!storage.is_unbound()).then_some(storage)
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

#[cold]
fn new_storage(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = private_type(rt, &TABLE_TYPE)?;
    // SAFETY: an empty table has no outgoing GC edges.
    let fresh = unsafe { native::alloc_direct(rt, ty, Table::default()) }?;
    instance::set_field(rt, this, STORAGE, fresh);
    Ok(fresh)
}

/// Recording-time proof for zero-argument `new Map()`/`new Set()`. Their public
/// constructors are mutable Python types; the caller guards both versions and
/// the callable in the exact staticmethod wrapper before bypassing the hooks.
pub fn empty_collection_plan(rt: &Rt, ctor: Value) -> Option<(Gc<Type>, Value, Value, Gc<Type>)> {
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
    Some((class, wrapper, target, type_rt(rt, &TABLE_TYPE)?))
}

/// Constructs the two fresh allocations used by the builtin zero-argument constructor.
///
/// # Safety
/// Both types come from the live `empty_collection_plan`, with its guards intact.
pub unsafe fn trace_empty_collection(rt: &mut Rt, class: Gc<Type>, table_class: Gc<Type>) -> PyResult<Value> {
    let object = instance::new(rt, class)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        // SAFETY: a newly allocated empty table has no outgoing edges.
        let table = unsafe { native::alloc_direct(rt, table_class, Table::default()) }?;
        instance::set_field(rt, object, STORAGE, table);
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
    instance::new(rt, cls)
}

pub(super) static MAP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(collection_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(map_init)),
    MethodDef::method("get", NativeFn::JsOneArg(map_get)),
    MethodDef::method("set", NativeFn::JsTwoArgs(map_set)),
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
            return None;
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
            return None;
        }
        let key = Key::fast(rt, key)?;
        // SAFETY: non-UNBOUND storage in an exact Map was made by `new_storage`.
        let table = unsafe { guarded(&storage) };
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

fn map_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    for_each_item(rt, iterable, |rt, entry| {
        if let Some(items) = Gc::<List>::exact(entry) {
            if let (Some(key), Some(value)) = (list::item_at(items, 0), list::item_at(items, 1))
                && !list::has_holes(items)
            {
                return store(rt, target, key, value);
            }
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, lookup_array_index(rt, items, 0)?.unwrap_or(Value::UNDEFINED));
                let value = lookup_array_index(rt, items, 1)?.unwrap_or(Value::UNDEFINED);
                store(rt, target, roots[0], value)
            });
        }
        let zero = int_value(0);
        let one = int_value(1);
        if Gc::<Dict>::downcast(entry).is_some() {
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, get_elem(rt, entry, zero)?);
                let value = get_elem(rt, entry, one)?;
                store(rt, target, roots[0], value)
            });
        }
        let key = container::getitem(rt, entry, zero)?;
        let value = container::getitem(rt, entry, one)?;
        store(rt, target, key, value)
    })?;
    Ok(Value::NONE)
}

/// Sets `key` to `value` in the table `target`.
fn store(rt: &mut Rt, target: Value, key: Value, value: Value) -> PyResult<()> {
    let key = Key::new(rt, key);
    table::of(&target).set(rt, target, key, value)
}

fn map_get(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(table::of(&target).get(rt, key).unwrap_or(Value::UNDEFINED))
}

fn map_set(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    store(rt, target, key, value)?;
    Ok(this)
}

fn collection_has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(Value::from_bool(table::of(&target).has(rt, key)))
}

fn collection_delete(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    Ok(Value::from_bool(table::of(&target).delete(rt, target, key)))
}

fn collection_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    table::of(&target).clear(rt, target);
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
    let target = storage(rt, this)?;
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
    let callback = super::callback::Callback::new(callback, this_arg);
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
    });

fn for_each_step(rt: &mut Rt, _: Value, cursor: Value, pair: Value) -> PyResult<Value> {
    let iterator = iterator_of(rt, &cursor)?;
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
    MethodDef::method("add", NativeFn::JsOneArg(set_add)),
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
    let target = storage(rt, this)?;
    for_each_item(rt, iterable, |rt, item| {
        let key = Key::new(rt, item);
        table::of(&target).set(rt, target, key, key.value())
    })?;
    Ok(Value::NONE)
}

fn set_add(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this)?;
    let key = Key::new(rt, key);
    table::of(&target).set(rt, target, key, key.value())?;
    Ok(this)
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

/// A live `Map`/`Set` iterator: it sees entries added before it reaches them and skips
/// deleted ones; once exhausted it stays done.
struct Iter {
    table: Value,
    pick: Pick,
    cursor: Cell<Cursor>,
    done: Cell<bool>,
}

// SAFETY: `trace` reports the only GC edge, the table, which is never reassigned; the cells
// hold plain data; dropping frees nothing.
unsafe impl NativeObject for Iter {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.table);
    }
}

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
    let iterator = Iter { table, pick, cursor: Cell::new(cursor), done: Cell::new(false) };
    // SAFETY: the iterator's only edge, `table`, is a `Value` held inline in the payload.
    unsafe { native::alloc_direct(rt, ty, iterator) }
}

/// The iterator payload of `this`.
fn iterator_of<'v>(rt: &mut Rt, this: &'v Value) -> PyResult<&'v Iter> {
    native::get::<Iter>(this).ok_or_else(|| type_error(rt, "not a Map or Set iterator"))
}

fn iterator_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iterator_of(rt, &this)?;
    Ok(this)
}

impl Iter {
    fn next_entry(&self, rt: &mut Rt) -> Option<(Value, Value)> {
        if self.done.get() {
            return None;
        }
        let mut cursor = self.cursor.get();
        let Some(entry) = table::of(&self.table).next(rt, self.table, &mut cursor) else {
            self.done.set(true);
            return None;
        };
        self.cursor.set(cursor);
        Some(entry)
    }
}

/// Try one nonallocating entry step. Misses (including holes, compaction and the end)
/// do not advance the cursor: normal `iterator_step` reconciles it against the live table.
pub(super) fn next_entry_pair(rt: &Rt, this: Value) -> Option<(Value, Value)> {
    if !is_iterator(rt, this) { return None }
    let iterator = native::get::<Iter>(&this)?;
    if iterator.pick != Pick::Entries || iterator.done.get() {
        return None;
    }
    let mut cursor = iterator.cursor.get();
    let pair = table::of(&iterator.table).pair_step(&mut cursor)?;
    iterator.cursor.set(cursor);
    Some(pair)
}

/// The iterator's next item, `None` once exhausted.
fn iterator_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let iterator = iterator_of(rt, &this)?;
    let Some((key, value)) = iterator.next_entry(rt) else {
        return Ok(None);
    };
    Ok(Some(match iterator.pick {
        Pick::Keys => key,
        Pick::Values => value,
        Pick::Entries => list::from_slice(rt, &[key, value])?,
    }))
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
    if !is_iterator(rt, value) {
        return Ok(None);
    }
    let iterator = iterator_of(rt, &value)?;
    let (table, pick, cursor, done) = (iterator.table, iterator.pick, iterator.cursor.get(), iterator.done.get());
    let map = type_rt(rt, &MAP_ITERATOR_TYPE) == Some(rt.type_of(value));
    let copy = alloc_iterator(rt, table, map, pick)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, copy);
        let copied = iterator_of(rt, &copy)?;
        copied.cursor.set(cursor);
        copied.done.set(done);
        let items = list::with_capacity(rt, 0)?;
        roots.set(1, items.value(rt));
        while let Some(item) = iterator_step(rt, copy)? {
            roots.set(2, item);
            list::append(rt, items, item)?;
        }
        let key_value = Value::from_bool(matches!(pick, Pick::Entries));
        list::from_slice(rt, &[items.value(rt), key_value]).map(Some)
    })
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
/// `TypeError` when `collection` is not a `Map` or `Set`; allocation failure of the table.
pub fn next_entry(rt: &mut Rt, collection: Value, cursor: &mut Cursor) -> PyResult<Option<(Value, Value)>> {
    let target = storage(rt, collection)?;
    Ok(table::of(&target).next(rt, target, cursor))
}

/// The number of entries of a `Map`/`Set`.
///
/// # Errors
/// `TypeError` when `collection` is not a `Map` or `Set`; allocation failure of the table.
pub fn len(rt: &mut Rt, collection: Value) -> PyResult<usize> {
    let target = storage(rt, collection)?;
    Ok(table::of(&target).len())
}

/// The `size` of an exact `Map` or `Set` read without the getter call, for the interpreter's
/// cached `size` reads (`js_cache`'s `Plan::NativeGetter`); `None` for any other receiver.
#[inline]
pub fn quick_size(rt: &Rt, this: Value) -> Option<Value> {
    let storage = trace_storage(rt, this, true).or_else(|| trace_storage(rt, this, false))?;
    int_value(i64::try_from(table::of(&storage).len()).ok()?).into()
}

// The trace operations share the interpreter's tables and key normalization; they decline
// only a key whose normalization would need a fallible bigint conversion.
// A subclass instance (`class LRU extends Map`) qualifies too: its type has a version a trace
// guards exactly, and the inherited builtins work on the same table field.
pub(super) fn trace_storage(rt: &Rt, this: Value, map: bool) -> Option<Value> {
    let key = if map { &JS_MAP_TYPE } else { &JS_SET_TYPE };
    let base = type_rt(rt, key)?;
    let ty = rt.type_of(this);
    let storage = if ty == base {
        // SAFETY: the exact collection type has a trailing storage field.
        unsafe { instance::field_unchecked(this, STORAGE) }
    } else if ty.version.get() != 0 && mro::is_subtype(ty, base) {
        instance::field(rt, this, STORAGE)
    } else {
        return None;
    };
    native::get::<Table>(&storage).is_some().then_some(storage)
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
    let (left, right) = (exact_storage(rt, a)?, exact_storage(rt, b)?);
    table::of(&left).deep_equal(rt, table::of(&right), map, child)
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
    } else if !(key.is_int() || key.is_dict() || key.is_list() || key.is_tuple() || key.is_func()) {
        // Only tags for which hashing the boxed bits is correct without reading
        // a payload.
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

pub(super) fn trace_key_supported(key: Value) -> bool {
    Key::normalize_fast(key).is_some()
}

pub(super) fn trace_probe(rt: &Rt, storage: Value, key: Value) -> Option<Option<Value>> {
    Key::fast(rt, key).map(|key| table::of(&storage).get(rt, key))
}

pub(super) fn trace_store(
    rt: &mut Rt,
    storage: Value,
    key: Value,
    value: Option<Value>,
) -> Option<PyResult<()>> {
    let key = Key::fast(rt, key)?;
    let value = value.unwrap_or(key.value());
    Some(table::of(&storage).set(rt, storage, key, value))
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

/// What a trace step of the `Map`/`Set` iterator `this` yields when
/// [`trace_iterator_entry`] takes an entry now: its exact class (the trace guards it) and pick.
pub(super) fn trace_iterator_plan(rt: &Rt, this: Value) -> Option<(Gc<Type>, Pick)> {
    if !is_iterator(rt, this) {
        return None;
    }
    let iterator = native::get::<Iter>(&this)?;
    let steps = !iterator.done.get() && table::of(&iterator.table).trace_steps(iterator.cursor.get());
    steps.then(|| (rt.type_of(this), iterator.pick))
}

/// Entry stride and offsets of the key, value and hash words of the entry address
/// [`trace_iterator_entry`] returns.
pub(super) const TRACE_ENTRY_LAYOUT: [i64; 4] = table::TRACE_ENTRY_LAYOUT;

/// The live count of a guarded private table, as a byte offset from its GC header.
pub(super) const TABLE_LIVE_OFFSET: i64 = Table::LIVE_OFFSET;

/// The head position of a guarded private table (the first live entry's while any is live),
/// as a byte offset from its GC header.
pub(super) const TABLE_HEAD_OFFSET: i64 = Table::HEAD_OFFSET;

/// The entry buffer address of a guarded private table, as a byte offset from its GC header.
pub(super) const TABLE_ENTRIES_OFFSET: i64 = Table::ENTRIES_OFFSET;

/// One step of the iterator `this` yielding `pick` (a [`Pick`] as `i64`): the address of the entry it passes, or 0,
/// with nothing changed, when the step needs the interpreter (another pick, the end, a hole,
/// a table that moved its entries). The entry is valid until the table next changes.
///
/// # Safety
/// `this` is of the exact class [`trace_iterator_plan`] gave.
pub(super) unsafe fn trace_iterator_entry(this: Value, pick: i64) -> usize {
    // SAFETY: caller contract; only `alloc_iterator` instantiates the iterator classes.
    let iterator = unsafe { native::get_unchecked::<Iter>(&this) };
    if iterator.done.get() || iterator.pick as i64 != pick {
        return 0;
    }
    let mut cursor = iterator.cursor.get();
    // SAFETY: an iterator's table is always a storage table.
    let Some(address) = unsafe { guarded(&iterator.table) }.trace_step(&mut cursor) else {
        return 0;
    };
    iterator.cursor.set(cursor);
    address
}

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
    let key = Key::fast(rt, key)?;
    // SAFETY: caller contract.
    Some(unsafe { guarded(&storage) }.get(rt, key))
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
    let key = Key::fast(rt, key)?;
    let value = value.unwrap_or(key.value());
    // SAFETY: caller contract.
    Some(unsafe { guarded(&storage) }.set(rt, storage, key, value))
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
    let key = Key::fast(rt, key)?;
    // SAFETY: caller contract.
    Some(unsafe { guarded(&storage) }.delete(rt, storage, key))
}

/// A fresh iterator over the table `storage` (of a trace's guarded receiver) of a `Map`
/// (`map`) or `Set`.
pub(super) fn trace_iterator(rt: &mut Rt, storage: Value, map: bool, pick: Pick) -> PyResult<Value> {
    alloc_iterator(rt, storage, map, pick)
}
