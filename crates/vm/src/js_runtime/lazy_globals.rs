//! Lazily resolved host globals, separate from Python's PEP 810 import table.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt};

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
    ("Buffer", "node:buffer", "Buffer"),
    ("ByteLengthQueuingStrategy", "internal:web", "ByteLengthQueuingStrategy"),
    ("CompressionStream", "internal:webstreams/compression", "CompressionStream"),
    ("CountQueuingStrategy", "internal:web", "CountQueuingStrategy"),
    ("CustomEvent", "internal:event-target", "CustomEvent"),
    ("DecompressionStream", "internal:webstreams/compression", "DecompressionStream"),
    ("Event", "internal:event-target", "Event"),
    ("EventTarget", "internal:event-target", "EventTarget"),
    ("File", "internal:web", "File"),
    ("FormData", "internal:web", "FormData"),
    ("Headers", "internal:web", "Headers"),
    ("Intl", "internal:intl", "default"),
    ("ReadableByteStreamController", "internal:web", "ReadableByteStreamController"),
    ("ReadableStream", "internal:web", "ReadableStream"),
    ("ReadableStreamBYOBReader", "internal:web", "ReadableStreamBYOBReader"),
    ("ReadableStreamBYOBRequest", "internal:web", "ReadableStreamBYOBRequest"),
    ("ReadableStreamDefaultController", "internal:web", "ReadableStreamDefaultController"),
    ("ReadableStreamDefaultReader", "internal:web", "ReadableStreamDefaultReader"),
    ("ResolveMessage", "internal:resolve-message", "ResolveMessage"),
    ("Response", "internal:web", "Response"),
    ("TextDecoder", "internal:encoding", "TextDecoder"),
    ("TextDecoderStream", "internal:web", "TextDecoderStream"),
    ("TextEncoder", "internal:encoding", "TextEncoder"),
    ("TextEncoderStream", "internal:web", "TextEncoderStream"),
    ("TransformStream", "internal:web", "TransformStream"),
    ("TransformStreamDefaultController", "internal:web", "TransformStreamDefaultController"),
    ("URL", "node:url", "URL"),
    ("URLSearchParams", "node:url", "URLSearchParams"),
    ("WebAssembly", "internal:webassembly", "default"),
    ("WritableStream", "internal:web", "WritableStream"),
    ("WritableStreamDefaultController", "internal:web", "WritableStreamDefaultController"),
    ("WritableStreamDefaultWriter", "internal:web", "WritableStreamDefaultWriter"),
    ("crypto", "node:crypto", "webcrypto"),
    ("performance", "node:perf_hooks", "performance"),
    ("process", "node:process", "default"),
];

fn index(key: Value) -> Option<usize> {
    let text = Gc::<Str>::exact(key)?;
    EXPORTS.iter().position(|&(name, _, _)| str_is(text, name))
}

fn bits(rt: &mut Rt, key: &'static StateKey) -> i64 {
    let value = vm_of(rt).state(key);
    if value.is_int() { value.as_int() } else { 0 }
}

fn is_global(rt: &mut Rt, object: Value) -> bool {
    object == vm_of(rt).state(&JS_BUILTINS_KEY) && Gc::<Dict>::exact(object).is_some()
}

/// Whether a host global exists without forcing its module to load.
pub(super) fn pending(rt: &mut Rt, object: Value, key: Value) -> bool {
    is_global(rt, object)
        && index(key).is_some_and(|index| {
            bits(rt, &DELETED) & (1 << index) == 0 && library::contains(EXPORTS[index].1)
        })
}

/// Appends unloaded names for own-name reflection without running their modules.
pub(super) fn append_names(rt: &mut Rt, object: Value, target: Gc<List>) -> PyResult<()> {
    if !is_global(rt, object) {
        return Ok(());
    }
    let storage = Gc::<Dict>::exact(object).expect("JS globals dict");
    let deleted = bits(rt, &DELETED);
    for (index, &(binding, specifier, _)) in EXPORTS.iter().enumerate() {
        if deleted & (1 << index) == 0 && library::contains(specifier) {
            let key = super::new_str(rt, binding)?;
            if dict::lookup(rt, storage, key)?.is_none() {
                list::append(rt, target, key)?;
            }
        }
    }
    Ok(())
}

/// Records successful deletion so a later miss does not recreate the global.
pub(super) fn delete(rt: &mut Rt, object: Value, key: Value) {
    if is_global(rt, object)
        && let Some(index) = index(key)
    {
        let deleted = bits(rt, &DELETED) | (1 << index);
        vm_of(rt).set_state(&DELETED, Value::int(deleted).expect("host global bitset"));
    }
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
    vm_of(rt).set_state(&RESOLVING, Value::int(resolving | flag).expect("host global bitset"));
    let loaded = library::load(vm_of(rt), specifier);
    vm_of(rt).set_state(&RESOLVING, Value::int(resolving).expect("host global bitset"));
    let module = loaded?;
    let value = super::modules::export_of(rt, module, export)?;
    let target = Gc::<Dict>::exact(object).expect("JS globals dict");
    if let Some(current) = super::global_property(rt, target, key)? {
        return Ok(Some(current));
    }
    if bits(rt, &DELETED) & flag != 0 {
        return Ok(None);
    }
    // `Bun` is a read-only, enumerable, non-configurable global, as in Bun.
    let host = binding != "Bun";
    properties::install_data(rt, target, key, value, properties::Attributes {
        writable: host,
        enumerable: !host,
        configurable: host,
    })?;
    Ok(Some(value))
}
