//! The JavaScript own properties of compiled JS functions: `length` and `name`
//! (non-writable, non-enumerable, configurable), `prototype` for constructors and
//! generators (writable, non-enumerable, non-configurable), and whatever JS code stores or
//! defines on them, with a `[[Prototype]]` that defaults to `Function.prototype`.
//!
//! The function's `__dict__` is the property dict, as for plain assignments before: the
//! descriptor metadata of [`properties`] (attributes, accessors, extensibility, a
//! `[[Prototype]]` override) lives in it once JS code needs it. The three built-in keys are
//! virtual until defined, always listed first; a deleted one leaves a [`DELETED`] marker in
//! the metadata. Plain stores of other keys on a function with no metadata stay Python
//! attribute stores (and the compiled caches for them); once metadata exists, the instance
//! dict caches refuse it (`objects::attrs::probe_load`).

use abi::{Value, rooted};
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Gc, PyResult, Rt, attrs};

use super::ops_helpers::MAX_CHAIN;
use super::properties::{self, Descriptor, Outcome, Property};
use super::{JS_FUNCTION_PROTO_KEY, call_this, int_value, is_js_object, state_rt, str_is};
use crate::function::{Function, FunctionField};

/// Metadata entry of a built-in key that was deleted.
const DELETED: Value = Value::NONE;
const READ_ONLY_MESSAGE: &str = "Attempted to assign to readonly property.";

/// `value` when it is a compiled JS function.
pub(super) fn js_function(value: Value) -> Option<Gc<Function>> {
    Gc::<Function>::exact(value).filter(|function| function.code().has_flags(CodeFlags::JS))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Builtin {
    Length,
    Name,
    Prototype,
}

fn builtin(function: Gc<Function>, key: Value) -> Option<Builtin> {
    let text = Gc::<Str>::exact(key)?;
    if str_is(text, "length") {
        Some(Builtin::Length)
    } else if str_is(text, "name") {
        Some(Builtin::Name)
    } else if str_is(text, "prototype") && has_prototype(function) {
        Some(Builtin::Prototype)
    } else {
        None
    }
}

/// Whether `function` is a generator or async generator function, whose generator objects
/// inherit from its `prototype`.
fn generator_kind(function: Gc<Function>) -> bool {
    let code = function.code();
    code.has_flags(CodeFlags::GENERATOR) || code.has_flags(CodeFlags::ASYNC_GENERATOR)
}

/// Before a generator function's `prototype` first changes: keeps its original value (made
/// now if nobody read it yet), the `[[Prototype]]` of the generator objects it made so far
/// ([`generator_prototype`]); later ones take the new value when created
/// ([`adopt_generator_prototype`]).
fn keep_original_prototype(rt: &mut Rt, function: Gc<Function>) -> PyResult<()> {
    if storage(function).is_some_and(|storage| properties::stashed(rt, storage).is_some()) {
        return Ok(());
    }
    let key = rt.name(objects::Name::Prototype);
    let Some(current) = own(rt, function, key)? else { return Ok(()) };
    rooted(rt, 1, |rt, roots| {
        roots.set(0, current.value());
        let storage = storage_or_new(rt, function)?;
        properties::stash(rt, storage, roots[0])
    })
}

/// The `[[Prototype]]` the generator object of `function` (a JS generator or async
/// generator function) has unless its own table overrides it: the function's original
/// `prototype` once that changed, else its `prototype`, made now if nobody read it yet
/// (an object: the property is a non-configurable data property, and only a change keeps
/// a non-object, which [`adopt_generator_prototype`] replaces).
pub(super) fn generator_prototype(rt: &mut Rt, function: Gc<Function>) -> PyResult<Value> {
    if let Some(original) = storage(function).and_then(|storage| properties::stashed(rt, storage)) {
        return Ok(original);
    }
    let key = rt.name(objects::Name::Prototype);
    Ok(own(rt, function, key)?.map_or(Value::UNDEFINED, |property| property.value()))
}

/// Where a lookup on a generator object of `function` without an own table continues: as
/// [`generator_prototype`], but with no allocation: `None` while that is a `prototype` nobody
/// made yet (a fresh object with no properties, so the lookup goes on at its prototype).
pub(super) fn generator_lookup_start(rt: &Rt, function: Gc<Function>) -> Option<Value> {
    let storage = storage(function)?;
    if let Some(original) = properties::stashed(rt, storage) {
        return Some(original);
    }
    let key = rt.name(objects::Name::Prototype);
    dict::lookup_fast(rt, storage, key).flatten()
}

/// Gives the new generator object `object` of `function` the `[[Prototype]]` the function's
/// changed `prototype` names (`%GeneratorPrototype%` or its async sibling, `fallback`, for a
/// non-object), as `OrdinaryCreateFromConstructor` reads it at creation. Nothing for a
/// function whose `prototype` never changed: its objects follow [`generator_prototype`].
pub(super) fn adopt_generator_prototype(rt: &mut Rt, function: Gc<Function>, object: Value, fallback: Value) -> PyResult<()> {
    let Some(storage) = storage(function) else { return Ok(()) };
    if properties::stashed(rt, storage).is_none() {
        return Ok(());
    }
    let key = rt.name(objects::Name::Prototype);
    let current = dict::lookup_fast(rt, storage, key).flatten().unwrap_or(Value::UNDEFINED);
    let proto = if is_js_object(current) && !current.is_none() { current } else { fallback };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, proto);
        let own = super::native_expando::materialize(rt, roots[0])?.expect("a JS generator's property table");
        properties::override_prototype(rt, own, roots[1])
    })
}

/// Constructors and generators have a `prototype`.
fn has_prototype(function: Gc<Function>) -> bool {
    let code = function.code();
    code.has_flags(CodeFlags::JS_CONSTRUCTABLE)
        || code.has_flags(CodeFlags::GENERATOR)
        || code.has_flags(CodeFlags::ASYNC_GENERATOR)
}

/// Whether `function` has an own property table ([`storage`]).
#[inline]
pub(super) fn has_own_table(function: Gc<Function>) -> bool {
    storage(function).is_some()
}

/// The function's `__dict__`, if made: its one trailing field (`function::DICT_FIELD`; the
/// function type has no subclasses, so the field is at a fixed place).
#[inline]
fn storage(function: Gc<Function>) -> Option<Gc<Dict>> {
    Gc::<Dict>::downcast(function.fields().get(usize::from(crate::function::DICT_FIELD)))
}

/// The own data entry `name` of a compiled JS function's property storage (a static such as
/// `Buffer.from` or `Foo.create`): the storage, the entry's index and its value, for method
/// and property caches that guard the storage's keys version (which every descriptor
/// change re-versions). `None` for another receiver, a virtual name (`length`, `name`, a
/// constructor's `prototype`), a name with descriptor metadata (non-default attributes, an
/// accessor) or an absent name.
pub fn function_own_slot(rt: &Rt, object: Value, name: Value) -> Option<(Gc<Dict>, u32, Value)> {
    let function = js_function(object)?;
    if builtin(function, name).is_some() {
        return None;
    }
    let map = storage(function)?;
    if let Some(data) = dict::metadata(map)
        && dict::lookup_fast(rt, data, name) != Some(None)
    {
        return None;
    }
    let (index, _, value) = dict::str_entry_slot(rt, map, Gc::<Str>::exact(name)?)?;
    Some((map, index, value))
}

/// The property storage of `object` when it is a compiled JS function that has one.
pub(crate) fn function_storage(object: Value) -> Option<Gc<Dict>> {
    storage(js_function(object)?)
}

/// The keys version of the descriptor metadata of `object`'s property storage (0 for none,
/// or one without a version), which [`function_own_data`] compares to skip its per-key
/// metadata probe: a name gaining metadata adds a key to that table.
pub fn function_metadata_keys(rt: &mut Rt, object: Value) -> u32 {
    function_storage(object)
        .and_then(dict::metadata)
        .map_or(0, |data| dict::keys_version(rt, data))
}

/// The own data property `name` that entry `index` of the property storage of the compiled
/// JS function `object` holds (as [`function_own_slot`] found it), checked without a keys
/// version (a storage holding an accessor has none): the entry still holds the very `name`,
/// which has no descriptor metadata, known without a probe while the metadata's keys version
/// is still `metadata_keys` ([`function_metadata_keys`], 0 when unknown). `None` otherwise.
/// Calls nothing.
pub fn function_own_data(rt: &Rt, object: Value, index: u32, name: Value, metadata_keys: u32) -> Option<Value> {
    let map = function_storage(object)?;
    let value = dict::identical_entry(map, index, name)?;
    match dict::metadata(map) {
        Some(data) if metadata_keys != 0 && data.keys_version.get() == metadata_keys => Some(value),
        Some(data) if dict::lookup_fast(rt, data, name) != Some(None) => None,
        _ => Some(value),
    }
}

fn storage_or_new(rt: &mut Rt, function: Gc<Function>) -> PyResult<Gc<Dict>> {
    if generator_kind(function) {
        // A `prototype` (or its stash) can only enter a generator function's table here.
        let flag = if function.code().has_flags(CodeFlags::ASYNC_GENERATOR) { &ASYNC_GENERATOR_TABLES } else { &GENERATOR_TABLES };
        flag.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    let value = function.value(rt);
    Ok(attrs::instance_dict(rt, value)?.expect("functions have a __dict__"))
}

/// Set once some JS generator function (async generator function) of any runtime in this
/// process wrote its own property table through this module ([`storage_or_new`]): until then
/// no generator object's lookup can start anywhere but at `%GeneratorPrototype%` (its async
/// sibling), whatever the object's function, which the method caches check before reading
/// the function. Process-wide, so only ever conservative.
static GENERATOR_TABLES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// See [`GENERATOR_TABLES`].
static ASYNC_GENERATOR_TABLES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether a JS generator function (async when `asynchronous`) may hold a `prototype` of its
/// own ([`GENERATOR_TABLES`]).
#[inline(always)]
pub(super) fn generator_tables(asynchronous: bool) -> bool {
    if asynchronous { &ASYNC_GENERATOR_TABLES } else { &GENERATOR_TABLES }.load(core::sync::atomic::Ordering::Relaxed)
}

fn deleted(rt: &mut Rt, storage: Option<Gc<Dict>>, key: Value) -> PyResult<bool> {
    let Some(data) = storage.and_then(dict::metadata) else { return Ok(false) };
    Ok(dict::lookup(rt, data, key)? == Some(DELETED))
}

fn has_metadata_entry(rt: &mut Rt, storage: Gc<Dict>, key: Value) -> PyResult<bool> {
    let Some(data) = dict::metadata(storage) else { return Ok(false) };
    Ok(dict::lookup(rt, data, key)?.is_some_and(|entry| entry != DELETED))
}

/// Whether `function`'s `name` and `length` are still its built-in ones: no in-place rename
/// changed `FunctionField::Name` from its immutable `code.name()`, and no own property table
/// holds (or deleted) either.
pub(super) fn builtin_name_length(function: Gc<Function>) -> bool {
    if function.field(FunctionField::Name) != function.code().name() {
        return false;
    }
    let names = |map: Gc<Dict>| {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(map, &mut cursor) {
            if Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "length") || str_is(text, "name")) {
                return true;
            }
        }
        false
    };
    storage(function).is_none_or(|storage| !names(storage) && dict::metadata(storage).is_none_or(|data| !names(data)))
}

/// `function`'s built-in `length`, whatever its own properties say now.
pub(super) fn builtin_length(rt: &mut Rt, function: Gc<Function>) -> PyResult<Value> {
    builtin_value(rt, function, Builtin::Length)
}

/// The default value of a built-in key.
fn builtin_value(rt: &mut Rt, function: Gc<Function>, which: Builtin) -> PyResult<Value> {
    let value = function.value(rt);
    match which {
        Builtin::Length => {
            let code = function.code();
            if let Some(length) = crate::code::js_function_length(super::vm_of(rt), code)? {
                return Ok(int_value(i64::from(length)));
            }
            let hidden = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
            Ok(int_value(i64::try_from(code.argcount().saturating_sub(hidden)).unwrap_or(0)))
        }
        Builtin::Name => Ok(function.field(FunctionField::Name)),
        Builtin::Prototype => {
            let code = function.code();
            let asynchronous = code.has_flags(CodeFlags::ASYNC_GENERATOR);
            if asynchronous || code.has_flags(CodeFlags::GENERATOR) {
                let proto = super::iterators::generator_proto(rt, asynchronous);
                let object = properties::create(rt, proto)?;
                rooted(rt, 1, |rt, roots| {
                    roots.set(0, object);
                    let storage = storage_or_new(rt, function)?;
                    let key = rt.name(objects::Name::Prototype);
                    dict::setitem(rt, storage, key, object)?;
                    Ok(object)
                })
            } else {
                super::materialize_function_prototype(rt, value)
            }
        }
    }
}

const fn builtin_flags(which: Builtin) -> (bool, bool, bool) {
    match which {
        Builtin::Length | Builtin::Name => (false, false, true),
        Builtin::Prototype => (true, false, false),
    }
}

/// `[[GetOwnProperty]]`.
pub(super) fn own(rt: &mut Rt, function: Gc<Function>, key: Value) -> PyResult<Option<Property>> {
    let storage = storage(function);
    let which = builtin(function, key);
    if let Some(storage) = storage
        && let Some(property) = properties::own(rt, storage, key)?
    {
        if let Some(which) = which
            && !has_metadata_entry(rt, storage, key)?
        {
            let (writable, enumerable, configurable) = builtin_flags(which);
            return Ok(Some(Property::data(property.value(), writable, enumerable, configurable)));
        }
        return Ok(Some(property));
    }
    let Some(which) = which else { return Ok(None) };
    if deleted(rt, storage, key)? {
        return Ok(None);
    }
    let value = builtin_value(rt, function, which)?;
    let (writable, enumerable, configurable) = builtin_flags(which);
    Ok(Some(Property::data(value, writable, enumerable, configurable)))
}

/// Stores `property` as the own property `key`.
fn save(rt: &mut Rt, function: Gc<Function>, key: Value, property: Property) -> PyResult<()> {
    rooted(rt, 4, |rt, roots| {
        roots.set(0, key);
        roots.set(1, property.value());
        roots.set(2, property.getter());
        roots.set(3, property.setter());
        if builtin(function, key) == Some(Builtin::Prototype) && generator_kind(function) {
            keep_original_prototype(rt, function)?;
        }
        let storage = storage_or_new(rt, function)?;
        if builtin(function, key).is_some() {
            // Record the attributes even when they are the ordinary defaults, which would
            // otherwise read as the built-in key's.
            let data = properties::metadata_of(rt, storage)?;
            if dict::lookup(rt, data, key)? == Some(DELETED) {
                dict::delitem(rt, data, key)?;
            }
            properties::save_explicit(rt, storage, key, property)
        } else {
            properties::save(rt, storage, key, property)
        }
    })
}

/// The function's `[[Prototype]]`.
pub(super) fn prototype(rt: &Rt, function: Gc<Function>) -> Value {
    storage(function)
        .and_then(|storage| properties::prototype(rt, storage))
        .unwrap_or_else(|| default_prototype(rt, function))
}

/// Code flags of the function kinds whose `[[Prototype]]` is not `Function.prototype`.
const KIND_FLAGS: u32 = CodeFlags::GENERATOR.bits() | CodeFlags::COROUTINE.bits() | CodeFlags::ASYNC_GENERATOR.bits();

/// Whether the JS function `function` is an ordinary function (a plain, arrow, method or
/// class constructor function), whose `[[Prototype]]` starts as `Function.prototype`, rather
/// than a generator or async function. Fixed by its code.
#[inline]
pub fn ordinary_kind(function: Gc<Function>) -> bool {
    function.code().flags() & KIND_FLAGS == 0
}

/// The `[[Prototype]]` a JS function is created with: `%GeneratorFunction.prototype%`,
/// `%AsyncFunction.prototype%` or `%AsyncGeneratorFunction.prototype%` by its kind, else
/// `Function.prototype`.
pub(super) fn default_prototype(rt: &Rt, function: Gc<Function>) -> Value {
    let code = function.code();
    let key = if ordinary_kind(function) {
        &JS_FUNCTION_PROTO_KEY
    } else if code.has_flags(CodeFlags::ASYNC_GENERATOR) {
        &super::JS_ASYNC_GENERATOR_FUNCTION_PROTO_KEY
    } else if code.has_flags(CodeFlags::GENERATOR) {
        &super::JS_GENERATOR_FUNCTION_PROTO_KEY
    } else {
        &super::JS_ASYNC_FUNCTION_PROTO_KEY
    };
    let proto = state_rt(rt, key);
    // Functions made while the runtime installs itself precede the kinds' prototypes.
    if proto.is_unbound() { state_rt(rt, &JS_FUNCTION_PROTO_KEY) } else { proto }
}

/// `[[Get]]` (`read`) or `HasProperty` of the JS function `function`, its own properties
/// first. Outer `None` when neither its own properties nor an overridden `[[Prototype]]`
/// decides (Python attributes and `Function.prototype` remain); `Some(None)` is a miss.
pub(super) fn lookup(
    rt: &mut Rt,
    function: Gc<Function>,
    receiver: Value,
    key: Value,
    read: bool,
) -> PyResult<Option<Option<Value>>> {
    if let Some(property) = own(rt, function, key)? {
        let value = if read { property.read(rt, receiver)? } else { Value::TRUE };
        return Ok(Some(Some(value)));
    }
    // A generator or async function's own kind prototype comes before `Function.prototype`
    // (on its chain): the whole chain answers. An ordinary function without an override
    // leaves the rest to the caller.
    let proto = match storage(function).and_then(|storage| properties::prototype(rt, storage)) {
        Some(proto) => proto,
        None if ordinary_kind(function) => return Ok(None),
        None => default_prototype(rt, function),
    };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, receiver);
        super::ops_helpers::lookup_chain(rt, proto, receiver, key, read).map(Some)
    })
}

/// A JS assignment; `false` leaves a plain store to Python's attribute protocol.
pub(super) fn set(rt: &mut Rt, function: Gc<Function>, key: Value, value: Value) -> PyResult<bool> {
    let storage = storage(function);
    if builtin(function, key).is_none() && storage.is_none_or(|storage| dict::metadata(storage).is_none()) {
        return Ok(false);
    }
    let outcome = assign(rt, function, key, value)?;
    properties::strict(rt, outcome)?;
    Ok(true)
}

fn assign(rt: &mut Rt, function: Gc<Function>, key: Value, value: Value) -> PyResult<Outcome> {
    let receiver = function.value(rt);
    rooted(rt, 3, |rt, roots| {
        roots.set(0, receiver);
        roots.set(1, key);
        roots.set(2, value);
        let current = own(rt, function, key)?;
        let found = match current {
            Some(property) => Some(property),
            None => inherited(rt, prototype(rt, function), key)?,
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
            save(rt, function, key, Descriptor::value_only(value).apply(Some(property)))?;
            return Ok(Ok(()));
        }
        if !extensible(rt, function) {
            return Ok(Err("Attempting to define property on object that is not extensible."));
        }
        save(rt, function, key, Property::data(value, true, true, true))?;
        Ok(Ok(()))
    })
}

fn inherited(rt: &mut Rt, start: Value, key: Value) -> PyResult<Option<Property>> {
    let mut current = start;
    for _ in 0..MAX_CHAIN {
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

/// `[[DefineOwnProperty]]`.
pub(super) fn define_own(rt: &mut Rt, function: Gc<Function>, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let current = own(rt, function, key)?;
        if current.is_none() && !extensible(rt, function) {
            return Ok(Err("Attempting to define property on object that is not extensible."));
        }
        if !requested.compatible(current, true) {
            return Ok(Err("Attempting to change configurable attribute of an unconfigurable property."));
        }
        let property = requested.apply(current);
        if renames_in_place(rt, function, key, property)? {
            crate::function::set_field(super::vm_of(rt), function, FunctionField::Name, property.value())?;
            return Ok(Ok(()));
        }
        save(rt, function, key, property)?;
        Ok(Ok(()))
    })
}

/// Whether defining `property` as `key` only gives the function another name: a string `name`
/// with the built-in attributes while the key is still the built-in one (never stored,
/// deleted or given other attributes). The name field then holds it, as it holds a declared
/// name, and the function keeps no property dict for it (`Object.defineProperty(f, "name",
/// { value })`, which libraries and N-API wrappers do for every function they make, would
/// otherwise cost each one a dict and its descriptor table).
fn renames_in_place(rt: &mut Rt, function: Gc<Function>, key: Value, property: Property) -> PyResult<bool> {
    if builtin(function, key) != Some(Builtin::Name)
        || property.accessor()
        || Gc::<Str>::exact(property.value()).is_none()
        || (property.writable(), property.enumerable(), property.configurable()) != builtin_flags(Builtin::Name)
    {
        return Ok(false);
    }
    let Some(storage) = storage(function) else { return Ok(true) };
    Ok(properties::own(rt, storage, key)?.is_none() && !has_metadata_entry(rt, storage, key)? && !deleted(rt, Some(storage), key)?)
}

/// `[[Delete]]`.
pub(super) fn delete(rt: &mut Rt, function: Gc<Function>, key: Value) -> PyResult<Outcome> {
    let Some(property) = own(rt, function, key)? else { return Ok(Ok(())) };
    if !property.configurable() {
        return Ok(Err("Unable to delete property."));
    }
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let storage = storage_or_new(rt, function)?;
        if dict::lookup(rt, storage, key)?.is_some() {
            dict::delitem(rt, storage, key)?;
        }
        properties::forget(rt, storage, key)?;
        if builtin(function, key).is_some() {
            let data = properties::metadata_of(rt, storage)?;
            properties::metadata_set(rt, storage, data, key, DELETED)?;
        }
        Ok(Ok(()))
    })
}

/// `[[OwnPropertyKeys]]`: the built-in keys, the other string keys, then the symbols.
pub(super) fn own_keys(rt: &mut Rt, function: Gc<Function>) -> PyResult<Gc<List>> {
    let storage = storage(function);
    let mut keys = Vec::new();
    for name in ["length", "name", "prototype"] {
        let key = super::name(rt, name)?;
        if builtin(function, key).is_some()
            && (storage.is_some_and(|storage| dict::get_str(storage, Gc::<Str>::exact(key).expect("a name")).is_some())
                || !deleted(rt, storage, key)?)
        {
            keys.push(key);
        }
    }
    let out = list::with_capacity(rt, keys.len())?;
    for key in keys {
        list::append(rt, out, key)?;
    }
    if let Some(storage) = storage {
        rooted(rt, 1, |rt, roots| {
            roots.set(0, out.value(rt));
            for symbols in [false, true] {
                let mut cursor = 0;
                while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
                    if key.is_str() == symbols || builtin(function, key).is_some() {
                        continue;
                    }
                    if !key.is_str() && !super::symbols::is_symbol_value(key) {
                        continue;
                    }
                    list::append(rt, out, key)?;
                }
            }
            Ok(())
        })?;
    }
    Ok(out)
}

pub(super) fn extensible(rt: &Rt, function: Gc<Function>) -> bool {
    storage(function).is_none_or(|storage| properties::extensible(rt, storage))
}

pub(super) fn prevent_extensions(rt: &mut Rt, function: Gc<Function>) -> PyResult<()> {
    let storage = storage_or_new(rt, function)?;
    properties::prevent_extensions(rt, storage)
}

/// `[[SetPrototypeOf]]`, reporting a refusal.
pub(super) fn set_prototype(rt: &mut Rt, function: Gc<Function>, proto: Value) -> PyResult<Outcome> {
    if prototype(rt, function) == proto {
        return Ok(Ok(()));
    }
    if !extensible(rt, function) {
        return Ok(Err("Attempted to assign to readonly property."));
    }
    let receiver = function.value(rt);
    let mut next = proto;
    for _ in 0..MAX_CHAIN {
        if next == receiver {
            return Ok(Err("Cyclic __proto__ value"));
        }
        if !is_js_object(next) {
            break;
        }
        next = properties::object_prototype(rt, next)?;
    }
    rooted(rt, 1, |rt, roots| {
        roots.set(0, proto);
        let storage = storage_or_new(rt, function)?;
        properties::override_prototype(rt, storage, proto)?;
        Ok(Ok(()))
    })
}
