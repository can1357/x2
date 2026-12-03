//! JavaScript symbols use ordinary identity-hashed heap objects as Python dict keys.

use abi::Value;
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{
    BuiltinType, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attrs, mro, slots,
    typeops,
};

use super::ops_helpers::js_to_string;
use super::{
    arg, name, new_str, put, registered, rust_text, state_rt, type_error, type_namespace, type_rt,
    vm_of,
};
use crate::function::Function;
use crate::{StateKey, TypeKey};

use super::JS_SYMBOL_VALUE_TYPE;
static CONSTRUCTOR: TypeKey = TypeKey::new("js.Symbol.constructor");
/// The shared prototype of symbol primitives and their wrappers.
pub(super) static JS_SYMBOL_PROTO_KEY: StateKey = StateKey::new("js.Symbol.prototype");
static REGISTRY: StateKey = StateKey::new("js.Symbol.registry");
static DISPOSE: StateKey = StateKey::new("js.Symbol.dispose");
static ASYNC_DISPOSE: StateKey = StateKey::new("js.Symbol.asyncDispose");
static TO_STRING_TAG: StateKey = StateKey::new("js.Symbol.toStringTag");
static TO_PRIMITIVE: StateKey = StateKey::new("js.Symbol.toPrimitive");
static ITERATOR: StateKey = StateKey::new("js.Symbol.iterator");
static ASYNC_ITERATOR: StateKey = StateKey::new("js.Symbol.asyncIterator");
static SPECIES: StateKey = StateKey::new("js.Symbol.species");
static HAS_INSTANCE: StateKey = StateKey::new("js.Symbol.hasInstance");
static IS_CONCAT_SPREADABLE: StateKey = StateKey::new("js.Symbol.isConcatSpreadable");
static MATCH: StateKey = StateKey::new("js.Symbol.match");
static MATCH_ALL: StateKey = StateKey::new("js.Symbol.matchAll");
static REPLACE: StateKey = StateKey::new("js.Symbol.replace");
static SEARCH: StateKey = StateKey::new("js.Symbol.search");
static SPLIT: StateKey = StateKey::new("js.Symbol.split");
struct SymbolValue {
    description: Value,
    registry_key: Value,
}

// SAFETY: both immutable outgoing GC edges are traced.
unsafe impl NativeObject for SymbolValue {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.description);
        tracer.value(self.registry_key);
    }
}

pub(super) fn is_symbol(_: &Rt, value: Value) -> bool {
    is_symbol_value(value)
}

/// Pure Symbol classification for the constructor-result and comparison helpers.
pub(super) fn is_symbol_value(value: Value) -> bool {
    native::get::<SymbolValue>(&value).is_some()
}

/// Registered symbols are never eligible as weak keys.
pub(super) fn is_registered(value: Value) -> bool {
    native::get::<SymbolValue>(&value).is_some_and(|symbol| !symbol.registry_key.is_undefined())
}

pub(super) fn is_constructor(rt: &Rt, value: Value) -> bool {
    value.is_obj() && type_rt(rt, &CONSTRUCTOR).is_some_and(|ty| ty.value(rt) == value)
}

/// The actual well-known key to look up on a resource object.
pub(super) fn dispose(rt: &Rt, asynchronous: bool) -> Value {
    state_rt(
        rt,
        if asynchronous {
            &ASYNC_DISPOSE
        } else {
            &DISPOSE
        },
    )
}

/// The well-known key for the synchronous or asynchronous iterator protocol.
pub(super) fn iterator(rt: &Rt, asynchronous: bool) -> Value {
    state_rt(
        rt,
        if asynchronous {
            &ASYNC_ITERATOR
        } else {
            &ITERATOR
        },
    )
}

/// The key consulted by JavaScript coercions on objects.
pub(super) fn to_primitive(rt: &Rt) -> Value {
    state_rt(rt, &TO_PRIMITIVE)
}

/// The key consulted by `Object.prototype.toString`.
pub(super) fn to_string_tag(rt: &Rt) -> Value {
    state_rt(rt, &TO_STRING_TAG)
}

/// The well-known symbol `Symbol.<name>`; `UNBOUND` before `Symbol` exists or for another
/// name.
pub(super) fn well_known(rt: &Rt, name: &str) -> Value {
    let Some(constructor) = type_rt(rt, &CONSTRUCTOR) else { return Value::UNBOUND };
    let mut cursor = 0;
    let namespace = type_namespace(constructor);
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        if Gc::<Str>::exact(key).is_some_and(|text| super::str_is(text, name)) && is_symbol_value(value) {
            return value;
        }
    }
    Value::UNBOUND
}

/// `Symbol.species`, consulted by `SpeciesConstructor`.
pub(super) fn species(rt: &Rt) -> Value {
    state_rt(rt, &SPECIES)
}

/// `Symbol.hasInstance`, consulted by `instanceof`.
pub(super) fn has_instance(rt: &Rt) -> Value {
    state_rt(rt, &HAS_INSTANCE)
}

/// `Symbol.isConcatSpreadable`, consulted by `Array.prototype.concat`.
pub(super) fn is_concat_spreadable(rt: &Rt) -> Value {
    state_rt(rt, &IS_CONCAT_SPREADABLE)
}

/// The string-matching protocol keys `String.prototype` methods delegate to.
#[derive(Clone, Copy)]
pub(super) enum Matcher {
    Match,
    MatchAll,
    Replace,
    Search,
    Split,
}

/// `Symbol.match`, `Symbol.matchAll`, `Symbol.replace`, `Symbol.search` or `Symbol.split`.
pub(super) fn matcher(rt: &Rt, which: Matcher) -> Value {
    state_rt(rt, match which {
        Matcher::Match => &MATCH,
        Matcher::MatchAll => &MATCH_ALL,
        Matcher::Replace => &REPLACE,
        Matcher::Search => &SEARCH,
        Matcher::Split => &SPLIT,
    })
}

pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let values = init_type(rt, &JS_SYMBOL_VALUE_TYPE, "symbol", native::layout(0), SYMBOL_METHODS)?;
    dict::register_js_symbol_type(rt, values);
    let layout = rt.ty(BuiltinType::Object).layout();
    let constructor = init_type(rt, &CONSTRUCTOR, "Symbol", layout, CONSTRUCTOR_METHODS)?;
    let namespace = type_namespace(constructor);
    for property in [
        "asyncIterator",
        "hasInstance",
        "isConcatSpreadable",
        "iterator",
        "match",
        "matchAll",
        "replace",
        "search",
        "species",
        "split",
        "toPrimitive",
        "toStringTag",
        "unscopables",
        "dispose",
        "asyncDispose",
    ] {
        let description = new_str(rt, &format!("Symbol.{property}"))?;
        let symbol = create(rt, description, Value::UNDEFINED)?;
        put(rt, namespace, property, symbol)?;
        match property {
            "dispose" => vm_of(rt).set_state(&DISPOSE, symbol),
            "asyncDispose" => vm_of(rt).set_state(&ASYNC_DISPOSE, symbol),
            "toStringTag" => vm_of(rt).set_state(&TO_STRING_TAG, symbol),
            "toPrimitive" => vm_of(rt).set_state(&TO_PRIMITIVE, symbol),
            "iterator" => vm_of(rt).set_state(&ITERATOR, symbol),
            "asyncIterator" => vm_of(rt).set_state(&ASYNC_ITERATOR, symbol),
            "species" => vm_of(rt).set_state(&SPECIES, symbol),
            "hasInstance" => vm_of(rt).set_state(&HAS_INSTANCE, symbol),
            "isConcatSpreadable" => vm_of(rt).set_state(&IS_CONCAT_SPREADABLE, symbol),
            "match" => vm_of(rt).set_state(&MATCH, symbol),
            "matchAll" => vm_of(rt).set_state(&MATCH_ALL, symbol),
            "replace" => vm_of(rt).set_state(&REPLACE, symbol),
            "search" => vm_of(rt).set_state(&SEARCH, symbol),
            "split" => vm_of(rt).set_state(&SPLIT, symbol),
            _ => {}
        }
    }
    let registry = dict::new(rt)?;
    vm_of(rt).set_state(&REGISTRY, registry);
    // `Symbol.prototype` is the view of the symbol value type (`layouts::install_symbol`,
    // which adds `@@toStringTag`): its methods and the `description` getter live in that
    // type's namespace.
    let namespace = type_namespace(values);
    for def in &PROTO_FUNCTIONS {
        let function = objects::descr::new_native_function(rt, def, Value::NONE)?;
        put(rt, namespace, def.name, function)?;
    }
    let function = objects::descr::new_native_function(rt, &TO_PRIMITIVE_METHOD, Value::NONE)?;
    let key = to_primitive(rt);
    dict::setitem(rt, namespace, key, function)?;
    let getter = objects::descr::new_native_function(rt, &DESCRIPTION_GET, Value::NONE)?;
    let accessor = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, getter);
        let property = rt.ty(BuiltinType::Property).value(rt);
        objects::call::call(rt, property, &[roots[0], Value::NONE], Value::NONE)
    })?;
    put(rt, namespace, "description", accessor)?;
    put(rt, globals, "Symbol", constructor.value(rt))
}

/// `thisSymbolValue(this)` for `Symbol.prototype.<method>`.
fn this_symbol(rt: &mut Rt, this: Value, method: &str) -> PyResult<Value> {
    if is_symbol_value(this) {
        return Ok(this);
    }
    super::globals::symbol_object_data(rt, this).ok_or_else(|| {
        type_error(rt, format_args!("Symbol.prototype.{method} requires that |this| be a symbol or a symbol object"))
    })
}

fn proto_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let symbol = this_symbol(rt, arg(args, 0), "toString")?;
    descriptive_string(rt, symbol)
}

fn proto_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    this_symbol(rt, arg(args, 0), "valueOf")
}

fn proto_to_primitive(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    this_symbol(rt, arg(args, 0), "[Symbol.toPrimitive]")
}

fn proto_description(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let symbol = this_symbol(rt, arg(args, 0), "description")?;
    description(rt, symbol)
}

/// A `Symbol.prototype` function: it takes `this` first and checks it itself, so a call on
/// another value throws JSC's `TypeError` rather than a Python descriptor's.
const fn proto_function(name: &'static str, length: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
        .with_js_receiver()
        .with_js_length(length)
}

/// `Symbol.prototype.toString` and `valueOf`.
static PROTO_FUNCTIONS: [MethodDef; 2] =
    [proto_function("toString", 0, proto_to_string), proto_function("valueOf", 0, proto_value_of)];

/// `Symbol.prototype[Symbol.toPrimitive](hint)`: the symbol itself.
static TO_PRIMITIVE_METHOD: MethodDef = proto_function("[Symbol.toPrimitive]", 1, proto_to_primitive);

/// The getter of `Symbol.prototype.description`.
static DESCRIPTION_GET: MethodDef = proto_function("get description", 0, proto_description);

fn init_type(
    rt: &mut Rt,
    key: &'static TypeKey,
    type_name: &'static str,
    layout: InstanceLayout,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    let base = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: type_name,
            module: "js",
            doc: None,
            layout,
            flags: TypeFlags::NONE,
            methods,
        },
        &[base],
    )?;
    vm_of(rt).register_type(key, ty);
    Ok(ty)
}

fn create(rt: &mut Rt, description: Value, key: Value) -> PyResult<Value> {
    let ty = registered(rt, &JS_SYMBOL_VALUE_TYPE)?;
    native::alloc(rt, ty, SymbolValue { description, registry_key: key })
}

fn new_symbol(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let description = match arg(args, 0) {
        v if v.is_undefined() => v,
        v => js_to_string(rt, v)?,
    };
    create(rt, description, Value::UNDEFINED)
}

fn symbol_for(rt: &mut Rt, _: Value, key: Value) -> PyResult<Value> {
    let key = js_to_string(rt, key)?;
    let registry = Gc::<Dict>::exact(state_rt(rt, &REGISTRY)).expect("symbol registry initialized");
    if let Some(value) = dict::lookup(rt, registry, key)? {
        return Ok(value);
    }
    let value = create(rt, key, key)?;
    dict::setitem(rt, registry, key, value)?;
    Ok(value)
}

/// `Symbol(description)`: a fresh, unregistered symbol.
pub(super) fn new_described(rt: &mut Rt, description: &str) -> PyResult<Value> {
    let description = new_str(rt, description)?;
    create(rt, description, Value::UNDEFINED)
}

/// `Symbol.for(key)`.
pub(super) fn for_key(rt: &mut Rt, key: &str) -> PyResult<Value> {
    let key = new_str(rt, key)?;
    symbol_for(rt, Value::NONE, key)
}

fn key_for(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if !is_symbol(rt, value) {
        return Err(type_error(rt, "Symbol.keyFor expects a symbol"));
    }
    Ok(native::get::<SymbolValue>(&value).expect("checked symbol").registry_key)
}

fn description(rt: &mut Rt, value: Value) -> PyResult<Value> {
    native::get::<SymbolValue>(&value)
        .map(|data| data.description)
        .ok_or_else(|| type_error(rt, "Symbol.prototype.description requires that |this| be a symbol or a symbol object"))
}

/// Dict-backed storage for own symbol keys, when present.
fn own_dict(rt: &Rt, obj: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::downcast(obj)
        .or_else(|| Gc::<Type>::downcast(obj).map(type_namespace))
        .or_else(|| super::native_props::storage(rt, obj))
        .or_else(|| super::typed_array::existing_expandos(rt, obj))
        .or_else(|| attrs::existing_dict(rt, obj))
}

/// The own data value of the ordinary symbol `key` on the exact plain dict `object`, with no
/// callback or allocation: `Some(Some(value))` for an own entry, `Some(None)` for an own miss
/// of a receiver whose `[[Prototype]]` is the default `Object.prototype` (the caller proves
/// that prototype's absence), `None` when the general path must decide. The receiver's
/// symbol entries must read as raw data: no metadata at all, a projected literal, or a
/// certified plain table (only symbol data flags; [`dict::learn_plain_table`], which `learn`
/// allows on a cold path). The global object keeps its virtual globals.
pub fn plain_symbol_own(rt: &Rt, object: Value, key: Value, learn: bool) -> Option<Option<Value>> {
    let map = Gc::<Dict>::exact(object)?;
    if dict::metadata(map).is_some()
        && !(map.shape.strings() != 0 && map.shape.get() == 0)
        && !map.shape.plain_table()
        && !(learn && dict::learn_plain_table(rt, map))
    {
        return None;
    }
    if object == state_rt(rt, &super::JS_BUILTINS_KEY) {
        return None;
    }
    match dict::lookup_fast(rt, map, key)? {
        Some(value) if objects::runtime::is_lazy_import(value) => None,
        found => Some(found),
    }
}

/// The nonzero receiver version and inline key position for a plain JS symbol
/// read or overwrite. Iterator exotics and descriptor-bearing instances keep their hooks.
pub fn inline_symbol_slot(rt: &Rt, obj: Value, key: Value) -> Option<(u32, u32)> {
    let (index, _) = attrs::inline_symbol(obj, key)?;
    let version = rt.type_of(obj).version.get();
    (version != 0 && super::class_prototype::ordinary_instance(rt, obj)
        && super::iterators::instance_proto(rt, obj).is_none()
        && super::ops_helpers::uses_python_methods(rt, obj)).then_some((version, index))
}

/// The nonzero class version and inline `(used, index)` at which `obj[key] = value` adds a
/// new symbol pair to a plain JS class instance, as [`set`] would: an ordinary symbol, the
/// receiver's hooks as for [`inline_symbol_slot`], and no class namespace on its MRO holding
/// `key` (a descriptor there decides the store). The version pins all of these but the
/// receiver's own pairs, which [`attrs::append_inline_symbol`] rechecks.
pub fn inline_symbol_add(rt: &Rt, obj: Value, key: Value) -> Option<(u32, u32, u32)> {
    let (used, index) = attrs::inline_symbol_append_slot(obj, key)?;
    let version = rt.type_of(obj).version.get();
    (version != 0 && stores_raw(rt, obj, key)).then_some((version, used, index))
}

/// Whether [`set`] of the symbol `key` on `obj` is a raw own store, which is then also
/// `CreateDataProperty`: an ordinary symbol, a plain JS class instance (no own descriptor
/// table, so extensible and all its own properties plain data, and none of the exotic
/// hooks `ops_helpers::set_symbol_prop` tries first) and no class namespace on its MRO
/// holding `key` (a descriptor there decides an assignment). Fixed by `type(obj)` and `key`
/// under the class version.
pub(super) fn stores_raw(rt: &Rt, obj: Value, key: Value) -> bool {
    if !is_symbol_value(key) || super::control::is_iterator_key(rt, key) {
        return false;
    }
    let ty = rt.type_of(obj);
    super::class_prototype::ordinary_instance(rt, obj)
        && super::iterators::instance_proto(rt, obj).is_none()
        && super::ops_helpers::uses_python_methods(rt, obj)
        && !super::native_expando_receiver(rt, obj)
        && mro::mro_types(ty).all(|base| dict::lookup_fast(rt, type_namespace(base), key) == Some(None))
}

/// The nonzero class version under which `obj[key]` reads `undefined` on a plain JS class
/// instance with no such own pair, as `ops_helpers::symbol_property` decides it:
/// an ordinary symbol, the receiver's hooks as for [`inline_symbol_slot`], live inline
/// storage (no dict) without a `key` pair, no class namespace on its MRO holding `key`,
/// and no prototype view declaring it, the views ending at `Object.prototype`. The version
/// pins everything but the receiver's own pairs, which the caller checks under a guard of
/// the receiver's exact inline header (a pair or a dict changes it), and `Object.prototype`,
/// whose absence of `key` the caller guards.
pub fn inline_symbol_miss(rt: &mut Rt, obj: Value, key: Value) -> Option<u32> {
    if !is_symbol_value(key) || super::control::is_iterator_key(rt, key) {
        return None;
    }
    let instance = Gc::<objects::instance::Instance>::downcast(obj)?;
    if instance.limit() == 0 || attrs::inline_symbol(obj, key).is_some() || attrs::existing_dict(rt, obj).is_some() {
        return None;
    }
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    let plain = version != 0
        && !ty.js_prototype.get().is_unbound()
        && super::class_prototype::ordinary_instance(rt, obj)
        && super::iterators::instance_proto(rt, obj).is_none()
        && super::ops_helpers::uses_python_methods(rt, obj)
        && !super::native_expando_receiver(rt, obj)
        && mro::mro_types(ty).all(|base| dict::lookup_fast(rt, type_namespace(base), key) == Some(None))
        && super::class_prototype::instance_lookup_misses(rt, ty, key);
    plain.then_some(version)
}

/// The nonzero class version under which `obj[key]` reads the plain JS class instance's
/// materialized dict (its inline storage retired, as an instance that took a pair past its
/// inline limit has): `Some((version, true))` when the dict holds `key` as plain data,
/// `Some((version, false))` when it lacks `key` and, as for [`inline_symbol_miss`], no
/// class namespace on the MRO or prototype view declares it (the caller guards
/// `Object.prototype`'s absence). The dict itself is read live ([`plain_symbol_own`]), so
/// the version pins only the hooks and the class side.
pub fn instance_symbol_dict(rt: &mut Rt, obj: Value, key: Value) -> Option<(u32, bool)> {
    if !is_symbol_value(key) || super::control::is_iterator_key(rt, key) {
        return None;
    }
    let instance = Gc::<objects::instance::Instance>::downcast(obj)?;
    if instance.limit() != 0 {
        return None;
    }
    let map = attrs::existing_dict(rt, obj)?;
    let found = plain_symbol_own(rt, map.value(rt), key, true)?.is_some();
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    let plain = version != 0
        && super::class_prototype::ordinary_instance(rt, obj)
        && super::iterators::instance_proto(rt, obj).is_none()
        && super::ops_helpers::uses_python_methods(rt, obj)
        && !super::native_expando_receiver(rt, obj)
        && (found
            || (mro::mro_types(ty).all(|base| dict::lookup_fast(rt, type_namespace(base), key) == Some(None))
                && super::class_prototype::instance_lookup_misses(rt, ty, key)));
    plain.then_some((version, found))
}

/// The nonzero class version under which [`instance_symbol_store`] performs `obj[key] =
/// value` as [`set`] does for the plain JS class instance `obj` and the ordinary symbol
/// `key`, whatever the receiver's own storage: no class namespace on its MRO holds `key`
/// (no descriptor decides the store), its hooks are those of [`inline_symbol_slot`], and
/// its class is not reparented (which a store through its JS chain would take). The version
/// pins all of these; the receiver's own storage is checked by the store itself.
pub fn instance_symbol_store_plan(rt: &Rt, obj: Value, key: Value) -> Option<u32> {
    if !is_symbol_value(key) || super::control::is_iterator_key(rt, key) {
        return None;
    }
    Gc::<objects::instance::Instance>::downcast(obj)?;
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    let plain = version != 0
        && super::class_prototype::ordinary_instance(rt, obj)
        && super::iterators::instance_proto(rt, obj).is_none()
        && super::ops_helpers::uses_python_methods(rt, obj)
        && !super::native_expando_receiver(rt, obj)
        && !super::class_prototype::reparented(rt, ty)
        && super::class_prototype::descriptor_storage(rt, obj).is_none()
        && mro::mro_types(ty).all(|base| dict::lookup_fast(rt, type_namespace(base), key) == Some(None));
    plain.then_some(version)
}

/// `obj[key] = value` under an [`instance_symbol_store_plan`] the caller guarded (the class
/// and its version): an inline pair overwritten or appended in place, else the instance's
/// dict (materialised first, as [`set`] does when the pair does not fit) written. Never
/// grows the class's symbol mask (that would modify the class under the caller's guard), so
/// the instance's dict takes a pair that does not fit. `Ok(false)`, with nothing done, for a
/// receiver whose dict carries descriptor metadata (a sealed, frozen or non-extensible
/// object, or an accessor): the ordinary `[[Set]]` decides those.
///
/// # Errors
/// Allocation failures.
pub fn instance_symbol_store(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(instance) = Gc::<objects::instance::Instance>::downcast(obj) else { return Ok(false) };
    if instance.limit() != 0 {
        if attrs::inline_symbol(obj, key).is_some() {
            // An own pair is overwritten in place.
            return attrs::try_store_inline_symbol(rt, obj, key, Some(value));
        }
        if let Some((used, index)) = attrs::inline_symbol_append_slot(obj, key)
            && attrs::append_inline_symbol(rt, obj, used, index, key, value)
        {
            return Ok(true);
        }
    } else if attrs::existing_dict(rt, obj).is_some_and(|map| dict::metadata(map).is_some()) {
        return Ok(false);
    }
    let Some(storage) = attrs::instance_dict(rt, obj)? else { return Ok(false) };
    if dict::metadata(storage).is_some() {
        return Ok(false);
    }
    dict::setitem(rt, storage, key, value)?;
    Ok(true)
}

fn inline_own(obj: Value, key: Value) -> Option<Value> {
    attrs::inline_symbol(obj, key).map(|(_, value)| value)
}

pub(super) fn own_value(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(value) = inline_own(obj, key) {
        return Ok(Some(value));
    }
    match own_dict(rt, obj) {
        Some(storage) => dict::lookup(rt, storage, key),
        None => Ok(None),
    }
}

/// Appends the object's own symbol keys in insertion order, without materialising inline
/// attributes.
pub(super) fn append_own_symbols(rt: &mut Rt, obj: Value, out: Gc<List>) -> PyResult<()> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, out.value(rt));
        super::native_props::own_storage(rt, obj)?;
        if super::arguments::items(rt, obj).is_some()
            && super::native_expando::storage(rt, obj).is_none()
        {
            let key = iterator(rt, false);
            return list::append(rt, out, key);
        }
        // A builtin prototype's `@@iterator` lives in a state slot, first among its symbols.
        if super::control::builtin_iterator_own(rt, obj) {
            let key = iterator(rt, false);
            list::append(rt, out, key)?;
        }
        if let Some(storage) = own_dict(rt, obj) {
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
                if is_symbol_value(key) {
                    list::append(rt, out, key)?;
                }
            }
        } else {
            for (key, _) in attrs::inline_symbol_properties(obj) {
                list::append(rt, out, key)?;
            }
        }
        Ok(())
    })
}

pub(super) fn delete(rt: &mut Rt, obj: Value, key: Value) -> PyResult<()> {
    let storage = if inline_own(obj, key).is_some() {
        if attrs::try_store_inline_symbol(rt, obj, key, None)? {
            return Ok(());
        }
        attrs::instance_dict(rt, obj)?
    } else {
        own_dict(rt, obj)
    };
    if let Some(storage) = storage
        && dict::lookup(rt, storage, key)?.is_some()
    {
        dict::delitem(rt, storage, key)?;
    }
    Ok(())
}

pub(super) fn get(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    get_impl(rt, obj, key, false)
}

/// [`get`] for a caller that only calls the result with `obj` as its receiver
/// ([`super::call_this`]): a function defined in a class body (`METHOD` code), which such a
/// call passes the receiver as its bound method would, comes back unbound instead of bound.
pub(super) fn get_for_call(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    get_impl(rt, obj, key, true)
}

fn get_impl(rt: &mut Rt, obj: Value, key: Value, for_call: bool) -> PyResult<Option<Value>> {
    let class = Gc::<Type>::downcast(obj);
    if class.is_none()
        && let Some(value) = own_value(rt, obj, key)?
    {
        return Ok(Some(value));
    }
    let owner = class.unwrap_or_else(|| rt.type_of(obj));
    for base in mro::mro_types(owner) {
        if let Some(value) = dict::lookup(rt, type_namespace(base), key)? {
            if for_call
                && class.is_none()
                && Gc::<Function>::exact(value)
                    .is_some_and(|function| function.code().has_flags(CodeFlags::METHOD))
            {
                return Ok(Some(value));
            }
            let instance = class.is_none().then_some(obj);
            return slots::descr_get(rt, value, instance, owner.value(rt)).map(Some);
        }
    }
    Ok(None)
}

pub(super) fn set(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    // A class's data descriptor (an accessor or a read-only member) decides the store.
    if Gc::<Type>::downcast(obj).is_none() && attrs::instance_attribute(rt, obj, key)?.is_none() {
        let owner = rt.type_of(obj);
        for base in mro::mro_types(owner) {
            if let Some(found) = dict::lookup(rt, type_namespace(base), key)? {
                if slots::is_data_descriptor(rt, found) {
                    return slots::descr_set(rt, found, obj, Some(value));
                }
                break;
            }
        }
    }
    if attrs::try_store_inline_symbol(rt, obj, key, Some(value))? {
        return Ok(());
    }
    let storage = if let Some(storage) = own_dict(rt, obj) {
        Some(storage)
    } else {
        attrs::instance_dict(rt, obj)?
    };
    if let Some(storage) = storage {
        dict::setitem(rt, storage, key, value)?;
    }
    Ok(())
}

/// A property function's name uses the symbol description in brackets, when present.
pub(super) fn function_name(rt: &mut Rt, symbol: Value) -> PyResult<Value> {
    let description = description(rt, symbol)?;
    if let Some(text) = Gc::<Str>::exact(description) {
        return new_str(rt, &format!("[{}]", rust_text(text)));
    }
    name(rt, "")
}

pub(super) fn descriptive_string(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let description =
        Gc::<Str>::downcast(description(rt, value)?).map_or_default(rust_text);
    new_str(rt, &format!("Symbol({description})"))
}

fn symbol_name(rt: &mut Rt, _: Value) -> PyResult<Value> {
    name(rt, "Symbol")
}

static SYMBOL_METHODS: &[MethodDef] = &[MethodDef::method("__repr__", NativeFn::NoArgs(descriptive_string))];

static CONSTRUCTOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: new_symbol,
    }),
    MethodDef::static_method("for", NativeFn::OneArg(symbol_for)),
    MethodDef::static_method("keyFor", NativeFn::OneArg(key_for)),
    MethodDef::getter("name", symbol_name),
];
