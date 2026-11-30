//! Lazily resolved host globals, separate from Python's PEP 810 import table.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt, intern};

use crate::registry::StateKey;

use super::{JS_BUILTINS_KEY, library, properties, str_is, vm_of};

static RESOLVING: StateKey = StateKey::new("js.globals.resolving");
static DELETED: StateKey = StateKey::new("js.globals.deleted");

/// Name, built-in module specifier, and export name.
const EXPORTS: &[(&str, &str, &str)] = &[
    ("AbortController", "internal:event-target", "AbortController"),
    ("Bun", "internal:bun/bun", "default"),
    ("AbortSignal", "internal:event-target", "AbortSignal"),
    ("Blob", "internal:web", "Blob"),
    ("BuildMessage", "internal:bun/build", "BuildMessage"),
    ("Buffer", "node:buffer", "Buffer"),
    ("ByteLengthQueuingStrategy", "internal:web", "ByteLengthQueuingStrategy"),
    ("CloseEvent", "internal:event-target", "CloseEvent"),
    ("CompressionStream", "internal:webstreams/compression", "CompressionStream"),
    ("CountQueuingStrategy", "internal:web", "CountQueuingStrategy"),
    ("CryptoKey", "internal:crypto/subtle", "CryptoKey"),
    ("CustomEvent", "internal:event-target", "CustomEvent"),
    ("DecompressionStream", "internal:webstreams/compression", "DecompressionStream"),
    ("ErrorEvent", "internal:event-target", "ErrorEvent"),
    ("Event", "internal:event-target", "Event"),
    ("EventTarget", "internal:event-target", "EventTarget"),
    ("File", "internal:web", "File"),
    ("FormData", "internal:web", "FormData"),
    ("Headers", "internal:web", "Headers"),
    ("Intl", "internal:intl", "default"),
    ("MessageEvent", "internal:event-target", "MessageEvent"),
    ("ReadableByteStreamController", "internal:web", "ReadableByteStreamController"),
    ("ReadableStream", "internal:web", "ReadableStream"),
    ("ReadableStreamBYOBReader", "internal:web", "ReadableStreamBYOBReader"),
    ("ReadableStreamBYOBRequest", "internal:web", "ReadableStreamBYOBRequest"),
    ("ReadableStreamDefaultController", "internal:web", "ReadableStreamDefaultController"),
    ("ReadableStreamDefaultReader", "internal:web", "ReadableStreamDefaultReader"),
    ("Request", "internal:fetch/request", "Request"),
    ("ResolveMessage", "internal:resolve-message", "ResolveMessage"),
    ("Response", "internal:web", "Response"),
    ("SubtleCrypto", "internal:crypto/subtle", "SubtleCrypto"),
    ("TextDecoder", "internal:encoding", "TextDecoder"),
    ("TextDecoderStream", "internal:web", "TextDecoderStream"),
    ("TextEncoder", "internal:encoding", "TextEncoder"),
    ("TextEncoderStream", "internal:web", "TextEncoderStream"),
    ("TransformStream", "internal:web", "TransformStream"),
    ("TransformStreamDefaultController", "internal:web", "TransformStreamDefaultController"),
    ("URL", "node:url", "URL"),
    ("URLSearchParams", "node:url", "URLSearchParams"),
    ("WebAssembly", "internal:webassembly", "default"),
    ("WebSocket", "internal:websocket", "WebSocket"),
    ("Worker", "internal:web-worker", "Worker"),
    ("WritableStream", "internal:web", "WritableStream"),
    ("WritableStreamDefaultController", "internal:web", "WritableStreamDefaultController"),
    ("WritableStreamDefaultWriter", "internal:web", "WritableStreamDefaultWriter"),
    ("crypto", "node:crypto", "webcrypto"),
    ("fetch", "internal:fetch/transport", "fetch"),
    ("performance", "node:perf_hooks", "performance"),
    ("process", "node:process", "default"),
];

/// The attributes of a host global before and after its module loads: Bun's (`process` and
/// `Buffer` are enumerable data properties there, as Node's bootstrap left them in x2).
fn attributes(binding: &str) -> properties::Attributes {
    let host = binding != "Bun";
    let enumerable = matches!(binding, "Bun" | "BuildMessage" | "process" | "Buffer");
    properties::Attributes { writable: host, enumerable, configurable: host }
}

/// Node's globals, in the order Node's bootstrap defined them right after the language's own
/// globals: they keep that place among the global object's keys ([`order_reserved`]), loaded
/// or not, until deleted.
const RESERVED: [&str; 2] = ["process", "Buffer"];

/// The global object's keys when [`reserve_node_globals`] ran (a dict used as a set, which
/// loses a key once it is deleted): [`RESERVED`] follow the last of them in key order.
static RESERVED_AFTER: StateKey = StateKey::new("js.globals.reserved_after");

/// Places Node's `process` and `Buffer` after the globals the language installed, as host
/// globals that load their modules on first use.
///
/// # Errors
/// Allocation failure.
pub(super) fn reserve_node_globals(vm: &mut crate::VmThread) -> PyResult<()> {
    let globals = Gc::<Dict>::exact(vm.state(&JS_BUILTINS_KEY)).expect("installed JS globals");
    let snapshot = dict::copy(&mut vm.rt, globals)?;
    vm.set_state(&RESERVED_AFTER, snapshot);
    Ok(())
}

/// Whether `key` is one of [`RESERVED`] that still holds its place (it was never deleted).
fn holds_place(deleted: u64, key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| RESERVED.iter().any(|name| str_is(text, name)))
        && index(key).is_some_and(|index| deleted & (1 << index) == 0)
}

/// Moves [`RESERVED`] among the global object's first `end` string keys in `target` (its own
/// keys, pending host globals included) to their place: right after the last key the global
/// object had when they were reserved, in [`RESERVED`] order, wherever their entries were
/// added when they loaded.
///
/// # Errors
/// A failed key comparison (none: the keys are strings).
pub(super) fn order_reserved(rt: &mut Rt, object: Value, target: Gc<List>, end: usize) -> PyResult<()> {
    if !is_global(rt, object) {
        return Ok(());
    }
    let Some(after) = Gc::<Dict>::exact(vm_of(rt).state(&RESERVED_AFTER)) else {
        return Ok(());
    };
    let deleted = bits(rt, &DELETED);
    let mut keys: Vec<Value> = (0..end).filter_map(|index| list::item_at(target, index)).collect();
    let mut reserved: Vec<Value> = keys.iter().copied().filter(|&key| holds_place(deleted, key)).collect();
    if reserved.is_empty() {
        return Ok(());
    }
    keys.retain(|&key| !holds_place(deleted, key));
    reserved.sort_by_key(|&key| {
        Gc::<Str>::exact(key).and_then(|text| RESERVED.iter().position(|name| str_is(text, name)))
    });
    let mut at = 0;
    for (index, &key) in keys.iter().enumerate() {
        if dict::lookup(rt, after, key)?.is_some() {
            at = index + 1;
        }
    }
    keys.splice(at..at, reserved);
    // The same keys in a new order: no allocation while some are out of the list.
    for (index, key) in keys.into_iter().enumerate() {
        let position = Value::int(index as i64).expect("a small index");
        list::setitem(rt, target, position, key)?;
    }
    Ok(())
}

fn index(key: Value) -> Option<usize> {
    let text = Gc::<Str>::exact(key)?;
    EXPORTS.iter().position(|&(name, _, _)| str_is(text, name))
}

// The `RESOLVING`/`DELETED` bitsets, one bit per `EXPORTS` entry, are kept as immediate floats:
// exact up to 2^53, so no allocation (immediate ints only hold 46 bits).
const _: () = assert!(EXPORTS.len() <= 53, "the host global bitsets hold 53 globals");

fn bits(rt: &mut Rt, key: &'static StateKey) -> u64 {
    let value = vm_of(rt).state(key);
    if value.is_float() { value.as_f64() as u64 } else { 0 }
}

fn set_bits(rt: &mut Rt, key: &'static StateKey, bits: u64) {
    vm_of(rt).set_state(key, Value::from_f64(bits as f64));
}

/// Whether `object` is the JS global object, which has host globals.
pub(super) fn is_global(rt: &mut Rt, object: Value) -> bool {
    object == vm_of(rt).state(&JS_BUILTINS_KEY) && Gc::<Dict>::exact(object).is_some()
}

/// Whether a host global exists without forcing its module to load.
pub(super) fn pending(rt: &mut Rt, object: Value, key: Value) -> bool {
    is_global(rt, object)
        && index(key).is_some_and(|index| {
            bits(rt, &DELETED) & (1 << index) == 0 && library::contains(EXPORTS[index].1)
        })
}

/// Appends unloaded names for own-key reflection without running their modules (only the
/// enumerable ones when `enumerable_only`).
pub(super) fn append_names(rt: &mut Rt, object: Value, target: Gc<List>, enumerable_only: bool) -> PyResult<()> {
    if !is_global(rt, object) {
        return Ok(());
    }
    let storage = Gc::<Dict>::exact(object).expect("JS globals dict");
    let deleted = bits(rt, &DELETED);
    for (index, &(binding, specifier, _)) in EXPORTS.iter().enumerate() {
        if deleted & (1 << index) == 0
            && library::contains(specifier)
            && (!enumerable_only || attributes(binding).enumerable)
        {
            let key = intern::intern_static(rt, binding)?;
            if dict::lookup(rt, storage, key)?.is_none() {
                list::append(rt, target, key)?;
            }
        }
    }
    let end = list::len(target);
    order_reserved(rt, object, target, end)
}

/// `[[Delete]]` of a host global, before its dict entry (if loaded) is deleted: refused for
/// a non-configurable one, else recorded so a later miss does not recreate the global.
pub(super) fn delete(rt: &mut Rt, object: Value, key: Value) -> properties::Outcome {
    // A deleted global that is defined again is added at the end, after Node's globals.
    if is_global(rt, object)
        && let Some(after) = Gc::<Dict>::exact(vm_of(rt).state(&RESERVED_AFTER))
    {
        if dict::remove_fast(rt, after, key).is_none() && dict::delitem(rt, after, key).is_err() {
            rt.clear_exception();
        }
    }
    if is_global(rt, object)
        && let Some(index) = index(key)
    {
        let deleted = bits(rt, &DELETED);
        if deleted & (1 << index) != 0 {
            return Ok(());
        }
        if !attributes(EXPORTS[index].0).configurable {
            return Err("Cannot delete non-configurable property");
        }
        set_bits(rt, &DELETED, deleted | (1 << index));
    }
    Ok(())
}

/// `[[GetOwnProperty]]` of any JS value, a pending host global resolved first: its
/// descriptor exists before its module loads.
pub(super) fn reflect_own(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<properties::Property>> {
    if let Some(found) = properties::reflect_own(rt, object, key)? {
        return Ok(Some(found));
    }
    if resolve(rt, object, key)?.is_some() {
        return properties::reflect_own(rt, object, key);
    }
    Ok(None)
}

/// Read a materialized string-keyed own data property. Accessors, lazy names and
/// Python key comparisons all decline before effects.
pub fn own_data(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    probe_own_data(rt, object, key).flatten()
}

/// A materialized own property (`Some(None)` for definite absence). A proxy, accessor
/// or a comparison requiring guest code leaves lookup to the original instruction.
pub fn probe_own_data(rt: &Rt, object: Value, key: Value) -> Option<Option<Value>> {
    let map = Gc::<Dict>::exact(object)?;
    if !key.is_str() || properties::is_accessor(rt, map, key) { return None; }
    dict::lookup_fast(rt, map, key)
}

/// Resolves a missing JS builtin global without putting accessors on the builtins dict.
pub(crate) fn resolve(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Value>> {
    if !is_global(rt, object) {
        return Ok(None);
    }
    let Some(index) = index(key) else { return Ok(None) };
    let flag = 1 << index;
    let (binding, specifier, export) = EXPORTS[index];
    if bits(rt, &DELETED) & flag != 0 || !library::contains(specifier) {
        return Ok(None);
    }
    let resolving = bits(rt, &RESOLVING);
    if resolving & flag != 0 {
        return Err(super::throw(
            rt,
            &super::JS_REFERENCE_ERROR_TYPE,
            Exc::NameError,
            format_args!("Cannot access '{binding}' during initialization of {specifier}"),
        ));
    }
    set_bits(rt, &RESOLVING, resolving | flag);
    let loaded = library::load(vm_of(rt), specifier);
    set_bits(rt, &RESOLVING, resolving);
    let module = loaded?;
    let value = super::modules::export_of(rt, module, export)?;
    let target = Gc::<Dict>::exact(object).expect("JS globals dict");
    if let Some(current) = super::global_property(rt, target, key)? {
        return Ok(Some(current));
    }
    if bits(rt, &DELETED) & flag != 0 {
        return Ok(None);
    }
    properties::install_data(rt, target, key, value, attributes(binding))?;
    Ok(Some(value))
}
