//! `structuredClone(value, { transfer })`: the HTML structured clone algorithm.
//!
//! As in the specification, cloning is `StructuredSerializeWithTransfer` followed by
//! `StructuredDeserializeWithTransfer`:
//! 1. the transfer list is validated (non-shared `ArrayBuffer`s and `MessagePort`s, no duplicates);
//! 2. `value` is serialized into *records*, the only place getters and other guest code run;
//! 3. after checking the buffers again, the registered MessagePort hook validates and moves
//!    all ports in one batch. Each buffer moves into a new buffer (even when not reached);
//! 4. the records are deserialized into the clone graph, running no guest code.
//!
//! A record is a GC list `[tag, clone, ...payload]` whose payload holds primitives and other
//! records. `clone` is the object the record deserializes to: filled in before the payload is
//! read, so cycles and aliases come out with the same shape, and set at serialization for
//! values copied there (`ArrayBuffer` bytes, a `Date`'s time, a `RegExp`'s source and flags,
//! a `DOMException`). The serialization memory, from each original object to its record, is
//! the table of a native `Map` (identity keys, traced), rooted for the whole call; every
//! record is reachable from it, and every clone from its record.
//!
//! Cloneable values: primitives other than symbols; ordinary objects (dicts, `JsProtoDict`s
//! and instances of JS classes, whose prototypes are not cloned: own enumerable string-keyed
//! properties are read with `[[Get]]` and become plain data properties of a new object);
//! arrays (holes kept); boxed Boolean, Number, String and BigInt values (their primitive
//! data only); `Map`, `Set`, `Date`, `RegExp`, `ArrayBuffer`, the typed arrays and `DataView`
//! (as the builtin classes, sharing the clone of their buffer); a
//! `SharedArrayBuffer`, whose clone shares its bytes (ADR 0194); the `Error` family and
//! `DOMException`. Anything else (functions, symbols, promises, weak collections, proxies,
//! Python objects, …) throws a `DataCloneError` `DOMException`.
//!
//! Platform objects the self-hosted library implements as JS classes (`Blob`, `File`)
//! register a *host cloner* through `internal:clone`'s `registerHostCloner(fn)`: before a
//! class instance is cloned as an ordinary object, each registered function is called with
//! it and the first result other than `undefined` is its clone, made at serialization.

use core::hash::{BuildHasherDefault, Hasher};
use core::ops::Range;
use std::collections::HashMap;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::runtime::try_rooted;
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Raised, Rt, SigArg, SigEffects, SigRet, attribute,
    attrs, call, instance, mro,
};

use super::buffers::{self, ElemKind, JS_DATA_VIEW_TYPE, JS_TYPED_ARRAY_KINDS};
use super::collections::{self, Cursor};
use super::ops_helpers::{get_prop, is_primitive, resize_list, set_index};
use super::{
    JS_ERROR_TYPE, JS_EVAL_ERROR_TYPE, JS_MAP_TYPE, JS_PROTO_DICT_TYPE, JS_RANGE_ERROR_TYPE,
    JS_REFERENCE_ERROR_TYPE, JS_SET_TYPE, JS_SYNTAX_ERROR_TYPE, JS_TYPE_ERROR_TYPE,
    JS_URI_ERROR_TYPE, arg, bigint, control, date, globals, int_value, is_callable, is_js_instance,
    js_to_string, name, number_value, own_keys, properties, registered, rust_text, str_is,
    symbols, type_error, type_rt, vm_of, web,
};
use crate::VmThread;
use crate::registry::{StateKey, TypeKey};

/// The functions registered by `registerHostCloner`, in registration order (a list).
static HOST_CLONERS: StateKey = StateKey::new("js.structuredClone.hostCloners");
/// Private brand check and batch ownership mover registered by the MessagePort module.
static PORT_BRAND: StateKey = StateKey::new("js.structuredClone.portBrand");
static MOVE_PORTS: StateKey = StateKey::new("js.structuredClone.movePorts");
/// The `internal:clone` module.
static CLONE_MODULE: StateKey = StateKey::new("js.library.clone");

extern "C" fn register_host_cloner_typed(th: *mut abi::Thread, cloner: Value) -> u64 {
    // SAFETY: compiled code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(register_host_cloner(rt, Value::UNDEFINED, &[cloner]))
}

static REGISTER_HOST_CLONER: NativeSig = NativeSig {
    entry: register_host_cloner_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

static CLONE_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("registerHostCloner", NativeFn::Positional { min: 1, max: 1, f: register_host_cloner })
        .with_sig(&REGISTER_HOST_CLONER),
    MethodDef::method("registerMessagePortTransfer", NativeFn::Positional { min: 2, max: 2, f: register_port_transfer }),
    MethodDef::method("isFileHandle", NativeFn::Positional { min: 1, max: 1, f: file_brand }),
];

/// Returns the `internal:clone` module.
///
/// # Errors
/// Allocation failures.
pub(super) fn clone_module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&CLONE_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    super::add_natives(&mut vm.rt, storage, CLONE_FUNCTIONS)?;
    vm.set_state(&CLONE_MODULE, module);
    Ok(module)
}

/// `registerHostCloner(fn)`: adds `fn` to the host cloners.
fn register_host_cloner(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let cloner = arg(args, 0);
    if !is_callable(rt, cloner) {
        return Err(type_error(rt, "registerHostCloner requires a function"));
    }
    let vm = vm_of(rt);
    let current = vm.state(&HOST_CLONERS);
    let list = match Gc::<List>::exact(current) {
        Some(list) => list,
        None => {
            let fresh = list::with_capacity(&mut vm.rt, 1)?;
            vm.set_state(&HOST_CLONERS, fresh.value(&vm.rt));
            fresh
        }
    };
    list::append(rt, list, cloner)?;
    Ok(Value::UNDEFINED)
}

/// `registerMessagePortTransfer(brand, movePorts)`: installs the hooks once per interpreter.
fn register_port_transfer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let brand = arg(args, 0);
    let mover = arg(args, 1);
    if !vm_of(rt).state(&PORT_BRAND).is_unbound() || !is_callable(rt, brand) || !is_callable(rt, mover) {
        return Err(type_error(rt, "Invalid MessagePort transfer registration"));
    }
    let vm = vm_of(rt);
    vm.set_state(&PORT_BRAND, brand);
    vm.set_state(&MOVE_PORTS, mover);
    Ok(Value::UNDEFINED)
}

/// Whether `value` is a `MessagePort`, by the brand `node:worker_threads` registered (false
/// before it loads).
pub(super) fn is_message_port(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let brand = vm_of(rt).state(&PORT_BRAND);
    Ok(!brand.is_unbound() && call::call(rt, brand, &[value], Value::NONE)? == Value::TRUE)
}

/// Undefined for other objects, false for a busy FileHandle when validating, else its
/// descriptor's owner (`node::fs`'s private state, never user properties).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(super) fn file_owner(rt: &mut Rt, value: Value, validate: bool) -> PyResult<Value> {
    super::node::fs::transfer_owner(rt, value, validate)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows)))]
pub(super) fn file_owner(_: &mut Rt, _: Value, _: bool) -> PyResult<Value> {
    Ok(Value::UNDEFINED)
}

fn file_brand(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(!file_owner(rt, args[0], false)?.is_undefined()))
}

/// A `FileHandle` over a received descriptor owner.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
pub(super) fn restore_file(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    super::node::fs::from_owner(rt, owner)
}

/// The clone a registered host cloner makes of the class instance `value`, if any.
fn host_clone(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    let Some(cloners) = Gc::<List>::exact(vm_of(rt).state(&HOST_CLONERS)) else {
        return Ok(None);
    };
    for index in 0..list::len(cloners) {
        let cloner = slot(cloners, index);
        let clone = call::call(rt, cloner, &[value], Value::NONE)?;
        if !clone.is_undefined() {
            return Ok(Some(clone));
        }
    }
    Ok(None)
}

static GLOBAL_FUNCTIONS: &[MethodDef] = &[MethodDef::method(
    "structuredClone",
    NativeFn::Positional {
        min: 1,
        max: NativeFn::VARARGS,
        f: structured_clone,
    },
)];

/// Adds `structuredClone` to the JS globals. Runs after the collections, buffers, `Date`
/// and `DOMException` exist.
///
/// # Errors
/// Allocation failures.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    super::add_natives(rt, globals, GLOBAL_FUNCTIONS)
}

// ---------------------------------------------------------------------------------------
// Records.
// ---------------------------------------------------------------------------------------

/// Record slot of the tag.
const TAG: usize = 0;
/// Record slot of the deserialized object (`undefined` until made).
const CLONE: usize = 1;
/// First payload slot.
const PAYLOAD: usize = 2;

/// A value copied at serialization: the record's clone is the result.
const LEAF: i64 = 0;
/// An ordinary object: `key, value` pairs.
const OBJECT: i64 = 1;
/// An array: its length, then `index, value` pairs of the present elements.
const ARRAY: i64 = 2;
/// A `Map`: `key, value` pairs.
const MAP: i64 = 3;
/// A `Set`: its members.
const SET: i64 = 4;
/// A typed array or `DataView`: buffer record, kind (`-1` for a `DataView`), byte offset,
/// length (`undefined` when tracking a resizable buffer's length).
const VIEW: i64 = 5;
/// An `Error`: kind ([`ERROR_KINDS`] index), flags ([`HAS_MESSAGE`], [`HAS_CAUSE`]), message,
/// cause.
const ERROR: i64 = 6;

/// The `Error` record has an own `message`.
const HAS_MESSAGE: i64 = 1;
/// The `Error` record has an own `cause`.
const HAS_CAUSE: i64 = 2;

/// The error constructors a cloned error can have, by `name`; any other name is `Error`.
pub(super) static ERROR_KINDS: [(&TypeKey, &str); 7] = [
    (&JS_ERROR_TYPE, "Error"),
    (&JS_EVAL_ERROR_TYPE, "EvalError"),
    (&JS_RANGE_ERROR_TYPE, "RangeError"),
    (&JS_REFERENCE_ERROR_TYPE, "ReferenceError"),
    (&JS_SYNTAX_ERROR_TYPE, "SyntaxError"),
    (&JS_TYPE_ERROR_TYPE, "TypeError"),
    (&JS_URI_ERROR_TYPE, "URIError"),
];

/// Slot `index` of a record.
fn slot(record: Gc<List>, index: usize) -> Value {
    list::item_at(record, index).unwrap_or(Value::UNDEFINED)
}

/// An int slot of a record.
fn int_slot(record: Gc<List>, index: usize) -> i64 {
    let value = slot(record, index);
    if value.is_int() { value.as_int() } else { 0 }
}

/// Appends `values` to `record`, keeping them alive across its growth.
fn push(rt: &mut Rt, record: Gc<List>, values: &[Value]) -> PyResult<()> {
    abi::rooted(rt, values.len(), |rt, roots| {
        roots.copy_from_slice(0, values);
        for index in 0..values.len() {
            list::append(rt, record, roots[index])?;
        }
        Ok(())
    })
}

/// Raises a `DataCloneError` `DOMException`.
pub(super) fn data_clone_error(rt: &mut Rt, message: &str) -> Raised {
    match web::new_dom_exception(rt, message, "DataCloneError") {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// The `DataCloneError` of a value that is not serializable.
fn uncloneable(rt: &mut Rt, value: Value) -> Raised {
    let shown = if symbols::is_symbol_value(value) {
        match symbols::descriptive_string(rt, value) {
            Ok(text) => Gc::<Str>::exact(text).map_or_else(|| "Symbol()".to_owned(), rust_text),
            Err(raised) => return raised,
        }
    } else {
        format!("#<{}>", rt.type_of(value).display_name())
    };
    data_clone_error(rt, &format!("{shown} could not be cloned."))
}

/// The detached-buffer `DataCloneError`.
fn detached(rt: &mut Rt) -> Raised {
    data_clone_error(rt, "An ArrayBuffer is detached and could not be cloned.")
}

/// Whether `value` is an ordinary JS dictionary: an exact dict or `JsProtoDict`.
pub(super) fn is_ordinary_dict(rt: &Rt, value: Value) -> bool {
    Gc::<Dict>::exact(value).is_some()
        || (value.is_obj() && type_rt(rt, &JS_PROTO_DICT_TYPE) == Some(rt.type_of(value)))
}

/// Whether `value` is an instance of a JS class deriving from nothing but JS classes: an
/// ordinary object whose only internal slots are its prototype and private elements.
pub(super) fn is_class_instance(rt: &Rt, value: Value) -> bool {
    if !value.is_obj() {
        return false;
    }
    let ty = rt.type_of(value);
    let object = rt.ty(BuiltinType::Object);
    super::class_prototype::is_js_class(ty)
        && mro::mro_types(ty).all(|base| base == object || super::class_prototype::is_js_class(base))
}

/// Serialization and deserialization state.
struct Cloner {
    /// The table of the memory `Map` (original object → record), rooted by the caller.
    memory: Value,
}

impl Cloner {
    /// The record of an already serialized object.
    fn recall(&self, rt: &Rt, original: Value) -> Option<Value> {
        collections::trace_probe(rt, self.memory, original).flatten()
    }

    fn finish_transfer(&self, rt: &mut Rt, item: Value, moved: Value) -> PyResult<()> {
        let record = self
            .recall(rt, item)
            .and_then(Gc::<List>::exact)
            .ok_or_else(|| rt.raise(Exc::SystemError, "a transferred object lost its record"))?;
        set_index(rt, record, CLONE, moved)
    }

    /// A new record `[tag, clone, ...payload]` for `original` (rooted by the caller),
    /// entered in the memory.
    fn record(&self, rt: &mut Rt, original: Value, tag: i64, clone: Value, payload: &[Value]) -> PyResult<Gc<List>> {
        abi::rooted(rt, payload.len() + 2, |rt, roots| {
            roots.set(0, clone);
            roots.copy_from_slice(1, payload);
            let mut items = Vec::with_capacity(payload.len() + 2);
            items.push(int_value(tag));
            items.push(clone);
            items.extend_from_slice(payload);
            let record = list::from_slice(rt, &items)?;
            roots.set(payload.len() + 1, record);
            match collections::trace_store(rt, self.memory, original, Some(record)) {
                Some(stored) => stored?,
                None => return Err(rt.raise(Exc::SystemError, "structuredClone memory refused an object key")),
            }
            Ok(Gc::<List>::exact(record).expect("fresh list"))
        })
    }

    // -----------------------------------------------------------------------------------
    // Serialization.
    // -----------------------------------------------------------------------------------

    /// `StructuredSerializeInternal`: a primitive itself, else the object's record.
    fn serialize(&self, rt: &mut Rt, value: Value) -> PyResult<Value> {
        if is_primitive(value) {
            return Ok(value);
        }
        if let Some(record) = self.recall(rt, value) {
            return Ok(record);
        }
        if symbols::is_symbol_value(value) {
            return Err(uncloneable(rt, value));
        }
        super::check_native_stack(rt)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, value);
            self.serialize_object(rt, value).map(|record| record.value(rt))
        })
    }

    fn serialize_object(&self, rt: &mut Rt, value: Value) -> PyResult<Gc<List>> {
        // Bun rejects these two intrinsic prototype objects, which have no wrapper data.
        if value == bigint::prototype(rt) || value == super::state_rt(rt, &symbols::JS_SYMBOL_PROTO_KEY) {
            return Err(data_clone_error(rt, "The object can not be cloned."));
        }
        if let Some(primitive) = globals::wrapper_data(rt, value) {
            if symbols::is_symbol_value(primitive) {
                return Err(data_clone_error(rt, "The object can not be cloned."));
            }
            let copy = globals::to_object(rt, primitive)?;
            return self.record(rt, value, LEAF, copy, &[]);
        }
        if let Some(buffer) = buffers::array_buffer(&value) {
            if buffer.is_shared() {
                // The clone is a new `SharedArrayBuffer` over the same bytes (HTML's
                // `[[ArrayBufferData]]` is shared, not copied).
                let Some(store) = buffers::shared_store(&value) else {
                    return Err(uncloneable(rt, value));
                };
                let clone = buffers::shared_buffer_from_store(rt, store)?;
                return self.record(rt, value, LEAF, clone, &[]);
            }
            let Some(copy) = buffers::clone_array_buffer(rt, value)? else {
                return Err(detached(rt));
            };
            return self.record(rt, value, LEAF, copy, &[]);
        }
        if let Some(parts) = buffers::view_parts(rt, value)? {
            let Some(parts) = parts else {
                return Err(data_clone_error(rt, "An ArrayBuffer view is out of bounds and could not be cloned."));
            };
            let buffer = self.serialize(rt, parts.buffer)?;
            let kind = parts.kind.map_or(-1, |kind| i64::from(kind as u8));
            let length = parts.length.map_or(Value::UNDEFINED, |length| int_value(length as i64));
            let offset = int_value(parts.byte_offset as i64);
            return self.record(rt, value, VIEW, Value::UNDEFINED, &[buffer, int_value(kind), offset, length]);
        }
        if date::is_date(rt, value) {
            let ctor = registered(rt, &date::JS_DATE_TYPE)?.value(rt);
            let Some(copy) = date::construct(rt, ctor, &[value])? else {
                return Err(rt.raise(Exc::SystemError, "Date construction declined"));
            };
            return self.record(rt, value, LEAF, copy, &[]);
        }
        if super::regexp::is_regexp(rt, value) {
            // The constructor copies the source and flags of a `RegExp` argument, not its
            // `lastIndex`.
            let class = super::regexp::regexp_type(rt)?.value(rt);
            let copy = call::call(rt, class, &[value], Value::NONE)?;
            return self.record(rt, value, LEAF, copy, &[]);
        }
        if collections::is_map(rt, value) || collections::is_set(rt, value) {
            return self.serialize_collection(rt, value);
        }
        if let Some(items) = super::js_array(rt, value) {
            return self.serialize_array(rt, value, items);
        }
        if web::is_dom_exception(rt, value) {
            let key = name(rt, "message")?;
            let message = get_prop(rt, value, key)?;
            let key = name(rt, "name")?;
            let error_name = get_prop(rt, value, key)?;
            let ctor = registered(rt, &web::JS_DOM_EXCEPTION_TYPE)?.value(rt);
            let Some(copy) = web::construct(rt, ctor, &[message, error_name])? else {
                return Err(rt.raise(Exc::SystemError, "DOMException construction declined"));
            };
            return self.record(rt, value, LEAF, copy, &[]);
        }
        if is_js_instance(rt, value, &JS_ERROR_TYPE) {
            return self.serialize_error(rt, value);
        }
        if !is_callable(rt, value) && is_class_instance(rt, value) {
            // Listed ports already have records. Neither port nor file handles are plain data.
            if is_message_port(rt, value)? || !file_owner(rt, value, false)?.is_undefined() {
                return Err(uncloneable(rt, value));
            }
            if let Some(clone) = host_clone(rt, value)? {
                return self.record(rt, value, LEAF, clone, &[]);
            }
            return self.serialize_ordinary(rt, value);
        }
        if is_ordinary_dict(rt, value) {
            return self.serialize_ordinary(rt, value);
        }
        Err(uncloneable(rt, value))
    }

    /// An ordinary object: its own enumerable string-keyed properties, read with `[[Get]]`
    /// when still present.
    fn serialize_ordinary(&self, rt: &mut Rt, value: Value) -> PyResult<Gc<List>> {
        let record = self.record(rt, value, OBJECT, Value::UNDEFINED, &[])?;
        let keys = own_keys(rt, value)?;
        let storage = Gc::<Dict>::downcast(value).filter(|_| is_ordinary_dict(rt, value));
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, keys.value(rt));
            for index in 0..list::len(keys) {
                let key = slot(keys, index);
                let present = match storage {
                    Some(storage) => properties::has_own(rt, storage, key)?,
                    None => match attrs::existing_dict(rt, value) {
                        Some(own) => dict::lookup(rt, own, key)?.is_some(),
                        None => false,
                    },
                };
                if !present {
                    continue;
                }
                let item = get_prop(rt, value, key)?;
                let serialized = self.serialize(rt, item)?;
                push(rt, record, &[key, serialized])?;
            }
            Ok(record)
        })
    }

    /// An array (or an instance of a class extending `Array`, cloned as a plain array): its
    /// length and its own enumerable string-keyed properties (elements, accessor elements
    /// and named properties alike), read with `[[Get]]` when still present.
    fn serialize_array(&self, rt: &mut Rt, value: Value, items: Gc<List>) -> PyResult<Gc<List>> {
        let length = list::len(items);
        if Gc::<List>::exact(value).is_some()
            && super::array_props::storage(items).is_none()
            && !list::has_holes(items)
        {
            // SAFETY: read-only scan, no allocation or guest code runs.
            let all_prim = unsafe { list::items_slice(&items) }
                .iter()
                .all(|&v| is_primitive(v) && !v.is_missing());
            if all_prim {
                let copy = list::copy_range(rt, items, 0, length)?;
                return self.record(rt, value, LEAF, copy, &[]);
            }
        }
        let record = self.record(rt, value, ARRAY, Value::UNDEFINED, &[int_value(length as i64)])?;
        let keys = own_keys(rt, value)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, keys.value(rt));
            for index in 0..list::len(keys) {
                let key = slot(keys, index);
                // A getter of an earlier element's object may shrink the array or delete
                // this property.
                if properties::reflect_own(rt, value, key)?.is_none() {
                    continue;
                }
                let item = get_prop(rt, value, key)?;
                let serialized = self.serialize(rt, item)?;
                push(rt, record, &[key, serialized])?;
            }
            Ok(record)
        })
    }

    /// A `Map` or `Set`: a snapshot of its entries, then each serialized.
    fn serialize_collection(&self, rt: &mut Rt, value: Value) -> PyResult<Gc<List>> {
        let is_map = collections::is_map(rt, value);
        let record = self.record(rt, value, if is_map { MAP } else { SET }, Value::UNDEFINED, &[])?;
        let entries = list::with_capacity(rt, 0)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, entries.value(rt));
            let mut cursor = Cursor::default();
            while let Some((key, item)) = collections::next_entry(rt, value, &mut cursor)? {
                if is_map {
                    push(rt, entries, &[key, item])?;
                } else {
                    push(rt, entries, &[key])?;
                }
            }
            for index in 0..list::len(entries) {
                let serialized = self.serialize(rt, slot(entries, index))?;
                push(rt, record, &[serialized])?;
            }
            Ok(record)
        })
    }

    /// An error: its kind by `name`, its own data `message` as a string and its own data
    /// `cause`.
    fn serialize_error(&self, rt: &mut Rt, value: Value) -> PyResult<Gc<List>> {
        let key = name(rt, "name")?;
        let error_name = get_prop(rt, value, key)?;
        let kind = Gc::<Str>::exact(error_name)
            .and_then(|text| ERROR_KINDS.iter().position(|(_, shown)| str_is(text, shown)))
            .unwrap_or(0);
        let message_key = name(rt, "message")?;
        let cause_key = name(rt, "cause")?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, Value::UNDEFINED);
            let mut flags = 0;
            if let Some(own) = attrs::existing_dict(rt, value)
                && let Some(raw) = dict::lookup(rt, own, message_key)?
            {
                roots.set(0, js_to_string(rt, raw)?);
                flags |= HAS_MESSAGE;
            }
            // `ToString` of the message may have changed the error's own properties.
            let cause = match attrs::existing_dict(rt, value) {
                Some(own) => dict::lookup(rt, own, cause_key)?,
                None => None,
            };
            if cause.is_some() {
                flags |= HAS_CAUSE;
            }
            let payload = [int_value(kind as i64), int_value(flags), roots[0]];
            let record = self.record(rt, value, ERROR, Value::UNDEFINED, &payload)?;
            let cause = match cause {
                Some(cause) => self.serialize(rt, cause)?,
                None => Value::UNDEFINED,
            };
            push(rt, record, &[cause])?;
            Ok(record)
        })
    }

    // -----------------------------------------------------------------------------------
    // Deserialization (no guest code runs).
    // -----------------------------------------------------------------------------------

    /// The clone of a serialized value.
    fn deserialize(&self, rt: &mut Rt, serialized: Value) -> PyResult<Value> {
        if is_primitive(serialized) {
            return Ok(serialized);
        }
        let Some(record) = Gc::<List>::exact(serialized) else {
            return Err(rt.raise(Exc::SystemError, "structuredClone record expected"));
        };
        let existing = slot(record, CLONE);
        if !existing.is_undefined() {
            return Ok(existing);
        }
        super::check_native_stack(rt)?;
        match int_slot(record, TAG) {
            OBJECT => {
                let count = (list::len(record) - PAYLOAD) / 2;
                let key = |i| slot(record, PAYLOAD + 2 * i);
                let template = dict::shared_js_template(rt, (0..count).map(key))?;
                let object = if let Some(template) = template {
                    dict::blank_literal(rt, template)?
                } else {
                    dict::with_capacity(rt, count)?.value(rt)
                };
                set_index(rt, record, CLONE, object)?;
                let storage = Gc::<Dict>::exact(object).expect("fresh dict");
                for i in 0..count {
                    let item = self.deserialize(rt, slot(record, PAYLOAD + 2 * i + 1))?;
                    if template.is_some() {
                        // SAFETY: the clone has not escaped this deserializer; its
                        // template initialized this slot before registering cycles.
                        unsafe { dict::set_value_at(rt, storage, i as u32, item) };
                    } else {
                        properties::define_data(rt, storage, key(i), item)?;
                    }
                }
                Ok(object)
            }
            ARRAY => {
                let items = list::with_capacity(rt, 0)?;
                let array = items.value(rt);
                set_index(rt, record, CLONE, array)?;
                resize_list(rt, items, usize::try_from(int_slot(record, PAYLOAD)).unwrap_or(0))?;
                let mut index = PAYLOAD + 1;
                while index + 1 < list::len(record) {
                    let item = self.deserialize(rt, slot(record, index + 1))?;
                    let descriptor = properties::Descriptor::plain(item);
                    let outcome = super::array_props::define_own(rt, items, slot(record, index), &descriptor)?;
                    properties::strict(rt, outcome)?;
                    index += 2;
                }
                Ok(array)
            }
            tag @ (MAP | SET) => self.deserialize_collection(rt, record, tag == MAP),
            VIEW => self.deserialize_view(rt, record),
            ERROR => self.deserialize_error(rt, record),
            _ => Err(rt.raise(Exc::SystemError, "structuredClone record has no clone")),
        }
    }

    fn deserialize_collection(&self, rt: &mut Rt, record: Gc<List>, is_map: bool) -> PyResult<Value> {
        let ty = registered(rt, if is_map { &JS_MAP_TYPE } else { &JS_SET_TYPE })?;
        let collection = instance::new(rt, ty)?;
        set_index(rt, record, CLONE, collection)?;
        let storage = new_table(rt, collection, is_map)?;
        let step = if is_map { 2 } else { 1 };
        let mut index = PAYLOAD;
        while index + step <= list::len(record) {
            let key = self.deserialize(rt, slot(record, index))?;
            let item = if is_map { Some(self.deserialize(rt, slot(record, index + 1))?) } else { None };
            insert(rt, storage, key, item)?;
            index += step;
        }
        Ok(collection)
    }

    fn deserialize_view(&self, rt: &mut Rt, record: Gc<List>) -> PyResult<Value> {
        let buffer = self.deserialize(rt, slot(record, PAYLOAD))?;
        let kind = int_slot(record, PAYLOAD + 1);
        let offset = slot(record, PAYLOAD + 2);
        let length = slot(record, PAYLOAD + 3);
        let args = [buffer, offset, length];
        let args = if length.is_undefined() { &args[..2] } else { &args[..] };
        let view = match u8::try_from(kind).ok().and_then(ElemKind::from_tag) {
            Some(kind) => {
                let class = registered(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])?;
                buffers::construct_builtin(rt, class, args)?
                    .ok_or_else(|| rt.raise(Exc::SystemError, "typed array construction declined"))?
            }
            None => {
                let class = registered(rt, &JS_DATA_VIEW_TYPE)?.value(rt);
                call::call(rt, class, args, Value::NONE)?
            }
        };
        set_index(rt, record, CLONE, view)?;
        Ok(view)
    }

    fn deserialize_error(&self, rt: &mut Rt, record: Gc<List>) -> PyResult<Value> {
        let kind = usize::try_from(int_slot(record, PAYLOAD)).unwrap_or(0).min(ERROR_KINDS.len() - 1);
        let flags = int_slot(record, PAYLOAD + 1);
        let message = slot(record, PAYLOAD + 2);
        let class = registered(rt, ERROR_KINDS[kind].0)?.value(rt);
        let error = call::call(rt, class, &[message], Value::NONE)?;
        set_index(rt, record, CLONE, error)?;
        if flags & HAS_CAUSE != 0 {
            let cause = self.deserialize(rt, slot(record, PAYLOAD + 3))?;
            let key = name(rt, "cause")?;
            attribute::setattr(rt, error, key, cause)?;
        }
        Ok(error)
    }
}

/// The table of a fresh `Map`/`Set` `collection`.
pub(super) fn new_table(rt: &mut Rt, collection: Value, is_map: bool) -> PyResult<Value> {
    debug_assert!(if is_map { collections::is_map(rt, collection) } else { collections::is_set(rt, collection) });
    collections::table_of(rt, collection)
}

/// Adds `key` (with `item` for a `Map`) to a collection table, as `set`/`add` do.
pub(super) fn insert(rt: &mut Rt, storage: Value, key: Value, item: Option<Value>) -> PyResult<()> {
    if let Some(stored) = collections::trace_store(rt, storage, key, item) {
        return stored;
    }
    // Only an exact Python int beyond `i128` (a JS number) declines the fast key: store the
    // number it converts to, as the collection methods do.
    let number = number_value(bigint::to_f64(rt, key));
    let item = item.or(Some(number));
    collections::trace_store(rt, storage, number, item)
        .unwrap_or_else(|| Err(rt.raise(Exc::SystemError, "a collection refused a number key")))
}

// ---------------------------------------------------------------------------------------
// Pure-data fast path (no transfer list, no accessors/metadata/holes/exotics).
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct FastBitsHasher(u64);

impl Hasher for FastBitsHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u64(&mut self, bits: u64) {
        let mixed = (bits >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 29);
    }
}

const FAST_FEW: usize = 16;

#[derive(Default)]
struct FastSeen {
    few: Vec<(u64, usize)>,
    many: Option<HashMap<u64, usize, BuildHasherDefault<FastBitsHasher>>>,
}

impl FastSeen {
    fn get(&self, bits: u64) -> Option<usize> {
        match &self.many {
            Some(many) => many.get(&bits).copied(),
            None => self.few.iter().find(|&&(seen, _)| seen == bits).map(|&(_, idx)| idx),
        }
    }

    fn insert(&mut self, bits: u64, idx: usize) {
        if let Some(many) = &mut self.many {
            many.insert(bits, idx);
        } else if self.few.len() < FAST_FEW {
            self.few.push((bits, idx));
        } else {
            let mut many: HashMap<u64, usize, BuildHasherDefault<FastBitsHasher>> =
                self.few.drain(..).collect();
            many.insert(bits, idx);
            self.many = Some(many);
        }
    }
}

fn starts_with_digit(text: Gc<Str>) -> bool {
    if let Some(units) = string::narrow_units(&text) {
        units.first().is_some_and(u8::is_ascii_digit)
    } else {
        string::code_points(text)
            .next()
            .is_some_and(|ch| (u32::from(b'0')..=u32::from(b'9')).contains(&ch))
    }
}

enum FastNode {
    Primitive(Value),
    LeafArray(Gc<List>),
    Array(Range<usize>),
    Object(Range<usize>),
    Ref(usize),
}

/// Clones a pure graph of primitives, dense plain arrays and plain objects without
/// allocating a JS `Map`, record lists or string index keys. Returns `Ok(None)` without
/// allocating or running guest code if any node requires the general `Cloner`.
fn try_fast_clone(rt: &mut Rt, root: Value) -> PyResult<Option<Value>> {
    if let Some(items) = Gc::<List>::exact(root)
        && list::js_properties(items).is_none()
        && !list::has_holes(items)
    {
        // SAFETY: read-only scan, no allocation or guest code runs.
        let all_prim = unsafe { list::items_slice(&items) }
            .iter()
            .all(|&v| is_primitive(v) && !v.is_missing());
        if all_prim {
            return list::copy_range(rt, items, 0, list::len(items)).map(Some);
        }
    }

    let bigint_proto = bigint::prototype(rt);
    let symbol_proto = super::state_rt(rt, &symbols::JS_SYMBOL_PROTO_KEY);

    let mut nodes = Vec::with_capacity(16);
    let mut pending = Vec::with_capacity(16);
    pending.push(root);
    let mut seen = FastSeen::default();

    while nodes.len() < pending.len() {
        let i = nodes.len();
        let value = pending[i];
        let node = if is_primitive(value) && !value.is_missing() {
            FastNode::Primitive(value)
        } else if let Some(prior) = seen.get(value.to_bits()) {
            FastNode::Ref(prior)
        } else if let Some(items) = Gc::<List>::exact(value) {
            if list::js_properties(items).is_some() || list::has_holes(items) {
                return Ok(None);
            }
            seen.insert(value.to_bits(), i);
            // SAFETY: Phase 1 runs no allocations or guest code.
            let slice = unsafe { list::items_slice(&items) };
            if slice.iter().all(|&v| is_primitive(v) && !v.is_missing()) {
                FastNode::LeafArray(items)
            } else {
                let start = pending.len();
                pending.extend_from_slice(slice);
                FastNode::Array(start..pending.len())
            }
        } else if let Some(object) = Gc::<Dict>::exact(value) {
            if value == bigint_proto
                || value == symbol_proto
                || dict::metadata(object).is_some()
                || globals::wrapper_data(rt, value).is_some()
            {
                return Ok(None);
            }
            seen.insert(value.to_bits(), i);
            let start = pending.len();
            let mut cursor = 0;
            while let Some((key, item)) = dict::next_item(object, &mut cursor) {
                let Some(key_str) = Gc::<Str>::exact(key) else {
                    return Ok(None);
                };
                if starts_with_digit(key_str) {
                    return Ok(None);
                }
                pending.push(key);
                pending.push(item);
            }
            FastNode::Object(start..pending.len())
        } else {
            return Ok(None);
        };
        nodes.push(node);
    }

    let mut templated = Vec::with_capacity(nodes.len());
    try_rooted(rt, nodes.len(), |rt, roots| {
        for (i, node) in nodes.iter().enumerate() {
            let value = match node {
                FastNode::Primitive(v) => {
                    templated.push(false);
                    *v
                }
                FastNode::LeafArray(src) => {
                    templated.push(false);
                    list::copy_range(rt, *src, 0, list::len(*src))?
                }
                FastNode::Array(children) => {
                    templated.push(false);
                    list::with_capacity(rt, children.len())?.value(rt)
                }
                FastNode::Object(children) => {
                    let count = children.len() / 2;
                    let start = children.start;
                    let template =
                        dict::shared_js_template(rt, (0..count).map(|k| pending[start + 2 * k]))?;
                    if let Some(template) = template {
                        templated.push(true);
                        dict::blank_literal(rt, template)?
                    } else {
                        templated.push(false);
                        dict::with_capacity(rt, count)?.value(rt)
                    }
                }
                FastNode::Ref(earlier) => {
                    templated.push(false);
                    roots[*earlier]
                }
            };
            roots.set(i, value);
        }
        for (i, node) in nodes.iter().enumerate() {
            match node {
                FastNode::Array(children) => {
                    let items = Gc::<List>::exact(roots[i]).expect("array shell");
                    for child in children.clone() {
                        list::append(rt, items, roots[child])?;
                    }
                }
                FastNode::Object(children) => {
                    let storage = Gc::<Dict>::exact(roots[i]).expect("object shell");
                    let count = children.len() / 2;
                    let start = children.start;
                    if templated[i] {
                        for pair in 0..count {
                            // SAFETY: fresh dict allocated from `shared_js_template` above.
                            unsafe {
                                dict::set_value_at(
                                    rt,
                                    storage,
                                    pair as u32,
                                    roots[start + 2 * pair + 1],
                                );
                            }
                        }
                    } else {
                        for pair in 0..count {
                            properties::define_data(
                                rt,
                                storage,
                                roots[start + 2 * pair],
                                roots[start + 2 * pair + 1],
                            )?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(Some(roots[0]))
    })
}

// ---------------------------------------------------------------------------------------
// structuredClone.
// ---------------------------------------------------------------------------------------

/// `structuredClone(value, options)`.
fn structured_clone(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let options = arg(args, 1);
    if options.is_undefined() || options.is_none() {
        if is_primitive(value) && !value.is_missing() {
            return Ok(value);
        }
        // A lone `ArrayBuffer` without a transfer list is a leaf: its copy is the whole clone,
        // with no memory map to build.
        if buffers::array_buffer(&value).is_some_and(|buffer| !buffer.is_shared()) {
            return buffers::clone_array_buffer(rt, value)?.ok_or_else(|| detached(rt));
        }
        if let Some(cloned) = abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, value);
            try_fast_clone(rt, value)
        })? {
            return Ok(cloned);
        }
    }
    abi::rooted(rt, 5, |rt, roots| {
        roots.set(0, value);
        let transfer = list::with_capacity(rt, 0)?;
        roots.set(1, transfer.value(rt));
        transfer_list(rt, options, transfer)?;
        let map_type = registered(rt, &JS_MAP_TYPE)?;
        let memory_map = instance::new(rt, map_type)?;
        roots.set(2, memory_map);
        let cloner = Cloner { memory: new_table(rt, memory_map, true)? };

        let mut ports = None;
        for index in 0..list::len(transfer) {
            let item = slot(transfer, index);
            let kind = if buffers::array_buffer(&item).is_some_and(|buffer| !buffer.is_shared()) {
                "ArrayBuffer"
            } else if is_message_port(rt, item)? {
                let items = match ports {
                    Some(items) => items,
                    None => {
                        let items = list::with_capacity(rt, 1)?;
                        roots.set(3, items.value(rt));
                        ports = Some(items);
                        items
                    }
                };
                list::append(rt, items, item)?;
                "MessagePort"
            } else {
                return Err(data_clone_error(rt, &format!("Value at index {index} does not have a transferable type.")));
            };
            if cloner.recall(rt, item).is_some() {
                return Err(data_clone_error(
                    rt,
                    &format!(
                        "{kind} at index {index} is a duplicate of an earlier {kind}. \
                         Duplicate entries are not allowed when transferring."
                    ),
                ));
            }
            cloner.record(rt, item, LEAF, item, &[])?;
        }

        let serialized = cloner.serialize(rt, value)?;

        for index in 0..list::len(transfer) {
            let item = slot(transfer, index);
            let Some(buffer) = buffers::array_buffer(&item) else { continue };
            if buffer.cell().is_detached() {
                return Err(detached(rt));
            }
            if let Some(reason) = buffers::transfer_refusal(rt, &item) {
                return Err(data_clone_error(rt, &format!("ArrayBuffer at index {index} could not be transferred: {reason}.")));
            }
        }
        if let Some(ports) = ports {
            // The hook checks every port before moving any of them; no guest getters run
            // between this point and the buffer moves below.
            let mover = vm_of(rt).state(&MOVE_PORTS);
            let src = ports.value(rt);
            let moved = call::call(rt, mover, &[src], Value::NONE)?;
            roots.set(4, moved);
            let moved = super::js_array(rt, moved)
                .filter(|items| list::len(*items) == list::len(ports))
                .ok_or_else(|| rt.raise(Exc::SystemError, "MessagePort mover returned an invalid batch"))?;
            for index in 0..list::len(ports) {
                cloner.finish_transfer(rt, slot(ports, index), slot(moved, index))?;
            }
        }
        for index in 0..list::len(transfer) {
            let item = slot(transfer, index);
            if buffers::array_buffer(&item).is_some() {
                let moved = buffers::transfer_array_buffer(rt, item)?;
                cloner.finish_transfer(rt, item, moved)?;
            }
        }

        cloner.deserialize(rt, serialized)
    })
}

/// The `transfer` member of the `StructuredSerializeOptions` dictionary `options`, as a
/// `sequence<object>` appended to `out`.
fn transfer_list(rt: &mut Rt, options: Value, out: Gc<List>) -> PyResult<()> {
    if options.is_undefined() || options.is_none() {
        return Ok(());
    }
    if is_primitive(options) || symbols::is_symbol_value(options) {
        return Err(type_error(
            rt,
            "Failed to execute 'structuredClone': The provided value is not of type 'StructuredSerializeOptions'.",
        ));
    }
    let key = name(rt, "transfer")?;
    let transfer = get_prop(rt, options, key)?;
    if transfer.is_undefined() {
        return Ok(());
    }
    let not_sequence = "Failed to execute 'structuredClone': Failed to read the 'transfer' property from \
                        'StructuredSerializeOptions': The provided value cannot be converted to a sequence.";
    if is_primitive(transfer) || symbols::is_symbol_value(transfer) {
        return Err(type_error(rt, not_sequence));
    }
    let Some(method) = control::iterator_property(rt, transfer)? else {
        return Err(type_error(rt, not_sequence));
    };
    control::for_each_value(rt, transfer, Some(method), |rt, item| {
        if is_primitive(item) || symbols::is_symbol_value(item) {
            return Err(type_error(
                rt,
                "Failed to execute 'structuredClone': Failed to read the 'transfer' property from \
                 'StructuredSerializeOptions': Iterator value is not an object.",
            ));
        }
        list::append(rt, out, item)
    })
}
