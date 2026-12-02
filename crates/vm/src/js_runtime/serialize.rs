//! `internal:serialize`: values as the wire bytes of JavaScriptCore's `SerializedScriptValue`
//! (version 14) and back, behind `bun:jsc`'s `serialize`/`deserialize`, the "advanced" IPC
//! serialization (`internal:bun/ipc`) and `node:worker_threads` messages (ADR 0194). Bytes
//! Bun writes read here and the other way round, for the types both have.
//!
//! - `serialize(value, transfers?)`: a `Uint8Array` of the version header and `value`;
//! - `deserialize(data, transfers?)`: the value the bytes of an `ArrayBuffer`,
//!   `SharedArrayBuffer` or view hold.
//!
//! Layout: `<version:uint32>` then one value. All integers are little-endian. Each value
//! starts with a one-byte tag:
//!   Array      1 <length:u32> (<index:u32> value)* [0xFFFFFFFD (name value)*] 0xFFFFFFFF
//!   Object     2 (name value)* 0xFFFFFFFF
//!   undefined 3, null 4, Int 5 <i32>, 0 → 6, 1 → 7, false 8, true 9, Double 10 <f64>
//!   Date       11 <time:f64>
//!   String     16 StringData, "" → 17
//!   RegExp     18 <source:StringData> <flags:StringData>
//!   reference  19 <object pool index>            (an object written before: aliases, cycles)
//!   MessagePort reference 20 <index:u32>         (an index into the carried ports, never pooled)
//!   ArrayBuffer 21 <byteLength:u64> <bytes>; resizable 54 <byteLength:u64> <max:u64> <bytes>
//!   transferred ArrayBuffer 23 <index:u32>, SharedArrayBuffer 34 <index:u32>  (when carried)
//!   view       22 <subtag:u8> <byteOffset:u64> <byteLength:u64> (ArrayBuffer | reference)
//!   boxed      true 24, false 25, String 26 StringData, "" 27, Number 28 <f64>, BigInt 48
//!   Set        29 value* 32 (name value)* 0xFFFFFFFF
//!   Map        30 (key value)* 31 (name value)* 0xFFFFFFFF
//!   BigInt     47 <sign:u8> <words:u32> <magnitude:u64*words>
//!   DOMException 51 <message:StringData> <name:StringData>
//!   Error      55 <kind:u8> <message?> <line:u32> <column:u32> <sourceURL?> <stack?>
//!              (`?` = <absent:u8> StringData when present)
//! StringData is `0xFFFFFFFE <string pool index>` for a string written before, else
//! `<length:u31 | latin1 flag 0x80000000>` and the latin-1 bytes or UTF-16 units. Pool indexes
//! are u8, u16 or u32 by the pool's size at that point. Objects enter the object pool in the
//! order they start (a view after its buffer). A view's subtag is 0 for a `DataView`, else its
//! element kind plus one; a byte length of `u64::MAX` tracks a resizable buffer's length.
//!
//! `transfers` (worker messages) is `{ shared, transfer, ports, files }`, arrays carried beside the
//! bytes: the serializer appends each `SharedArrayBuffer` it meets to `shared` and writes its
//! index (the receiver gets a buffer over the same store), writes a buffer listed in
//! `transfer` as its index there (the receiver gets the moved storage) and a `MessagePort` as
//! its index in `ports`, which must list it. FileHandles similarly carry an index in `files`
//! using a private worker tag. The bytes alone cannot rebuild any of these resources.
//!
//! Serializable: primitives other than symbols, plain objects (ordinary objects and instances
//! of JS classes: own enumerable string-keyed properties, read with `[[Get]]`), arrays (holes
//! and extra named properties kept), `Map`, `Set`, `Date`, `RegExp`, `ArrayBuffer` (a
//! `SharedArrayBuffer` is copied as one without `transfers`), typed arrays, `DataView`, the
//! `Error` family and `DOMException`. Anything else throws a `DataCloneError` `DOMException`;
//! nesting deeper than 40000 objects throws a `RangeError`. Malformed bytes throw
//! `TypeError: Unable to deserialize data.`, as does a `RangeError` while rebuilding.
//!
//! Both directions walk containers with an explicit stack, so the nesting limit holds on a
//! worker thread's smaller native stack. The pooled objects and the snapshots of keys and
//! entries stay in a list rooted for the call: the collector does not move objects, so the
//! writer's pool keyed by object identity stays valid while getters run.

use std::collections::HashMap;

use abi::Value;
use num_bigint::{BigInt, Sign};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, call, instance, int};

use super::buffers::{self, ElemKind, JS_DATA_VIEW_TYPE, JS_TYPED_ARRAY_KINDS, ViewParts};
use super::collections::{self, Cursor};
use super::ops_helpers::{get_prop, lookup_array_index, number_of, property_index, resize_list, set_index, set_prop};
use super::properties::{self, Descriptor};
use super::structured_clone::{self, ERROR_KINDS};
use super::{
    JS_ERROR_TYPE, JS_MAP_TYPE, JS_RANGE_ERROR_TYPE, JS_SET_TYPE, add_natives, arg, bigint, date, from_utf16,
    int_value, is_callable, is_js_instance, js_array, js_to_string, name, number_value, own_keys, range_error,
    regexp, registered, symbols, type_error, web,
};
use crate::VmThread;
use crate::registry::StateKey;

const VERSION: u32 = 14;
/// Containers nested deeper than this do not serialize (JSC's `maximumFilterRecursion`).
const MAX_DEPTH: usize = 40000;

const ARRAY: u8 = 1;
const OBJECT: u8 = 2;
const UNDEFINED: u8 = 3;
const NULL: u8 = 4;
const INT: u8 = 5;
const ZERO: u8 = 6;
const ONE: u8 = 7;
const FALSE: u8 = 8;
const TRUE: u8 = 9;
const DOUBLE: u8 = 10;
const DATE: u8 = 11;
const STRING: u8 = 16;
const EMPTY_STRING: u8 = 17;
const REGEXP: u8 = 18;
const OBJECT_REFERENCE: u8 = 19;
const MESSAGE_PORT_REFERENCE: u8 = 20;
const ARRAY_BUFFER: u8 = 21;
const ARRAY_BUFFER_VIEW: u8 = 22;
const ARRAY_BUFFER_TRANSFER: u8 = 23;
const TRUE_OBJECT: u8 = 24;
const FALSE_OBJECT: u8 = 25;
const STRING_OBJECT: u8 = 26;
const EMPTY_STRING_OBJECT: u8 = 27;
const NUMBER_OBJECT: u8 = 28;
const SET: u8 = 29;
const MAP: u8 = 30;
const NON_MAP_PROPERTIES: u8 = 31;
const NON_SET_PROPERTIES: u8 = 32;
const SHARED_ARRAY_BUFFER: u8 = 34;
const BIGINT: u8 = 47;
const BIGINT_OBJECT: u8 = 48;
const DOM_EXCEPTION: u8 = 51;
const RESIZABLE_ARRAY_BUFFER: u8 = 54;
const ERROR_INSTANCE: u8 = 55;
/// Private packet tag, not emitted by the public, resource-less serializer.
const FILE_HANDLE_REFERENCE: u8 = 0xf0;

const TERMINATOR: u32 = 0xffff_ffff;
const STRING_POOL: u32 = 0xffff_fffe;
const NON_INDEX_PROPERTIES: u32 = 0xffff_fffd;
const LATIN1: u32 = 0x8000_0000;
/// A view's byte length when it tracks its resizable buffer's length.
const AUTO_LENGTH: u64 = u64::MAX;
/// Lengths and offsets above `Number.MAX_SAFE_INTEGER` are malformed.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

static MODULE: StateKey = StateKey::new("js.internal_serialize");

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("serialize", NativeFn::Positional { min: 0, max: 2, f: serialize }),
    MethodDef::method("deserialize", NativeFn::Positional { min: 0, max: 2, f: deserialize }),
];

/// The `internal:serialize` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, FUNCTIONS)?;
    vm.set_state(&MODULE, module);
    Ok(module)
}

/// The `DataCloneError` of a value the format cannot hold.
fn clone_error(rt: &mut Rt) -> Raised {
    structured_clone::data_clone_error(rt, "The object can not be cloned.")
}

/// The `TypeError` of malformed bytes.
fn malformed(rt: &mut Rt) -> Raised {
    type_error(rt, "Unable to deserialize data.")
}

/// The resources a worker message carries beside its bytes: the arrays `shared` (its
/// `SharedArrayBuffer`s), `transfer` (the `ArrayBuffer`s it moves) and `ports` (its
/// `MessagePort`s). A member that is no array is `None`.
#[derive(Clone, Copy)]
struct Carried {
    shared: Option<Gc<List>>,
    transfer: Option<Gc<List>>,
    ports: Option<Gc<List>>,
    files: Option<Gc<List>>,
}

impl Carried {
    /// The `transfers` argument; `None` when it is `undefined` or `null`.
    fn of(rt: &mut Rt, transfers: Value) -> PyResult<Option<Self>> {
        if transfers.is_undefined() || transfers.is_none() {
            return Ok(None);
        }
        let member = |rt: &mut Rt, key: &'static str| -> PyResult<Option<Gc<List>>> {
            let key = name(rt, key)?;
            let value = get_prop(rt, transfers, key)?;
            Ok(js_array(rt, value))
        };
        Ok(Some(Self {
            shared: member(rt, "shared")?, transfer: member(rt, "transfer")?,
            ports: member(rt, "ports")?, files: member(rt, "files")?,
        }))
    }
}

/// The index of `value` in `items`, by identity.
fn position(items: Gc<List>, value: Value) -> Option<u32> {
    (0..list::len(items)).find(|&index| list::item_at(items, index) == Some(value)).map(|index| index as u32)
}

/// `serialize(value, transfers?)`.
fn serialize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let carried = Carried::of(rt, arg(args, 1))?;
    if carried.is_some_and(|carried| carried.shared.is_none() || carried.transfer.is_none()) {
        return Err(type_error(rt, "internal:serialize: transfers needs the arrays shared and transfer"));
    }
    abi::rooted(rt, 1, |rt, roots| {
        let kept = list::with_capacity(rt, 0)?;
        roots.set(0, kept.value(rt));
        let mut writer = Writer { out: Vec::with_capacity(64), strings: HashMap::new(), objects: HashMap::new(), kept, carried };
        writer.u32(VERSION);
        writer.value(rt, value)?;
        buffers::uint8_from_vec(rt, writer.out)
    })
}

/// `deserialize(data, transfers?)`.
fn deserialize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let data = arg(args, 0);
    if buffers::array_buffer(&data).is_none() && buffers::typed_array(&data).is_none() && buffers::data_view(&data).is_none() {
        return Err(type_error(rt, "First argument must be an ArrayBuffer"));
    }
    // A copy: another thread may write a `SharedArrayBuffer` meanwhile.
    let bytes = buffers::with_source(rt, data, |_, bytes| Ok(bytes.to_vec()))?;
    let carried = Carried::of(rt, arg(args, 1))?;
    abi::rooted(rt, 3, |rt, roots| {
        let strings = list::with_capacity(rt, 0)?;
        roots.set(0, strings.value(rt));
        let objects = list::with_capacity(rt, 0)?;
        roots.set(1, objects.value(rt));
        let kept = list::with_capacity(rt, 0)?;
        roots.set(2, kept.value(rt));
        let mut reader = Reader { bytes: &bytes, at: 0, strings, objects, kept, carried };
        match reader.read(rt) {
            Ok(value) => Ok(value),
            Err(Fail::Malformed) => Err(malformed(rt)),
            Err(Fail::Raised(raised)) => {
                let exception = rt.exception_value();
                if is_js_instance(rt, exception, &JS_RANGE_ERROR_TYPE) {
                    rt.clear_exception();
                    return Err(malformed(rt));
                }
                Err(raised)
            }
        }
    })
}

// ---------------------------------------------------------------------------------------
// Writing.
// ---------------------------------------------------------------------------------------

/// Which members of an object remain to be written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// An array's elements, by index.
    Elements,
    /// A `Map`'s keys and values or a `Set`'s members, from the snapshot.
    Entries,
    /// Own enumerable string-keyed properties, from the snapshot of their names.
    Named,
}

/// An object being written.
#[derive(Clone, Copy)]
struct WriteFrame {
    object: Value,
    phase: Phase,
    /// The next element and the length, of an array.
    index: usize,
    length: usize,
    /// The entries or names being walked, and the next one.
    snapshot: Option<Gc<List>>,
    at: usize,
    /// The tag that ends a `Map`'s or `Set`'s entries.
    marker: u8,
}

struct Writer {
    out: Vec<u8>,
    /// Each StringData written in full (its length word and units) → its pool index.
    strings: HashMap<Box<[u8]>, u32>,
    /// Each object written, by identity → its pool index.
    objects: HashMap<u64, u32>,
    /// Roots the pooled objects (so no address is reused while pooled) and the snapshots.
    kept: Gc<List>,
    carried: Option<Carried>,
}

impl Writer {
    fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn f64(&mut self, value: f64) {
        self.u64(value.to_bits());
    }

    /// A pool index, sized by the pool's current size.
    fn index(&mut self, size: usize, index: u32) {
        if size <= 0xff {
            self.u8(index as u8);
        } else if size <= 0xffff {
            self.out.extend_from_slice(&(index as u16).to_le_bytes());
        } else {
            self.u32(index);
        }
    }

    fn keep(&self, rt: &mut Rt, value: Value) -> PyResult<()> {
        list::append(rt, self.kept, value)
    }

    fn pool(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        self.keep(rt, object)?;
        let index = self.objects.len() as u32;
        self.objects.insert(object.to_bits(), index);
        Ok(())
    }

    /// Writes a reference and returns true when `object` was written before; else pools it.
    fn seen(&mut self, rt: &mut Rt, object: Value) -> PyResult<bool> {
        if let Some(&known) = self.objects.get(&object.to_bits()) {
            self.u8(OBJECT_REFERENCE);
            self.index(self.objects.len(), known);
            return Ok(true);
        }
        self.pool(rt, object)?;
        Ok(false)
    }

    /// StringData: a pool reference, or the string's length and code units.
    fn string(&mut self, text: Gc<Str>) {
        let start = self.out.len();
        encode(&mut self.out, text);
        if let Some(&known) = self.strings.get(&self.out[start..]) {
            self.out.truncate(start);
            self.u32(STRING_POOL);
            self.index(self.strings.len(), known);
        } else {
            let index = self.strings.len() as u32;
            self.strings.insert(self.out[start..].into(), index);
        }
    }

    fn nullable(&mut self, text: Option<Gc<Str>>) {
        self.u8(u8::from(text.is_none()));
        if let Some(text) = text {
            self.string(text);
        }
    }

    fn number(&mut self, number: f64) {
        let int = number.fract() == 0.0 && (-2_147_483_648.0..=2_147_483_647.0).contains(&number);
        if int && !(number == 0.0 && number.is_sign_negative()) {
            match number as i32 {
                0 => self.u8(ZERO),
                1 => self.u8(ONE),
                int => {
                    self.u8(INT);
                    self.u32(int as u32);
                }
            }
        } else {
            self.u8(DOUBLE);
            self.f64(number);
        }
    }

    /// A JS BigInt (its integer kernel operand `n`).
    fn bigint(&mut self, n: Value) {
        let (sign, words) = int::with_big(n, BigInt::to_u64_digits);
        self.u8(u8::from(sign == Sign::Minus));
        self.u32(words.len() as u32);
        for word in words {
            self.u64(word);
        }
    }

    /// The value's bytes, without the version header.
    fn value(&mut self, rt: &mut Rt, root: Value) -> PyResult<()> {
        if self.terminal(rt, root)? {
            return Ok(());
        }
        let mut stack: Vec<WriteFrame> = Vec::new();
        stack.extend(self.open(rt, root, 0)?);
        while let Some(&frame) = stack.last() {
            let mut frame = frame;
            let Some(member) = self.member(rt, &mut frame)? else {
                stack.pop();
                continue;
            };
            let top = stack.len() - 1;
            stack[top] = frame;
            if !self.terminal(rt, member)? {
                let child = self.open(rt, member, stack.len())?;
                stack.extend(child);
            }
        }
        Ok(())
    }

    /// Writes a value without members; false, writing nothing, for an array, plain object,
    /// `Map` or `Set`, whose members the caller walks.
    fn terminal(&mut self, rt: &mut Rt, value: Value) -> PyResult<bool> {
        if value.is_undefined() {
            self.u8(UNDEFINED);
        } else if value.is_none() {
            self.u8(NULL);
        } else if value.is_bool() {
            self.u8(if value.as_bool() { TRUE } else { FALSE });
        } else if let Some(number) = number_of(value) {
            self.number(number);
        } else if value.is_bigint() {
            // A Python int beyond the immediate range: a JS number.
            let number = bigint::to_f64(rt, value);
            self.number(number);
        } else if value.is_str() {
            let text = Gc::<Str>::downcast(value).expect("a string value");
            if string::len(text) == 0 {
                self.u8(EMPTY_STRING);
            } else {
                self.u8(STRING);
                self.string(text);
            }
        } else if let Some(n) = bigint::integer(value) {
            self.u8(BIGINT);
            self.bigint(n);
        } else if symbols::is_symbol_value(value) || is_callable(rt, value) {
            return Err(clone_error(rt));
        } else {
            return self.object(rt, value);
        }
        Ok(true)
    }

    /// [`Self::terminal`] for an object that is no function.
    fn object(&mut self, rt: &mut Rt, value: Value) -> PyResult<bool> {
        if js_array(rt, value).is_some()
            || collections::is_map(rt, value)
            || collections::is_set(rt, value)
            || structured_clone::is_ordinary_dict(rt, value)
        {
            return Ok(false);
        }
        if date::is_date(rt, value) {
            if !self.seen(rt, value)? {
                self.u8(DATE);
                self.f64(date::time_value(rt, value));
            }
        } else if regexp::is_regexp(rt, value) {
            if !self.seen(rt, value)? {
                self.u8(REGEXP);
                let source = text_of(rt, value, "source")?;
                self.string(source);
                let flags = text_of(rt, value, "flags")?;
                self.string(flags);
            }
        } else if web::is_dom_exception(rt, value) {
            if !self.seen(rt, value)? {
                self.u8(DOM_EXCEPTION);
                let message = text_of(rt, value, "message")?;
                self.string(message);
                let error_name = text_of(rt, value, "name")?;
                self.string(error_name);
            }
        } else if is_js_instance(rt, value, &JS_ERROR_TYPE) {
            if !self.seen(rt, value)? {
                self.error(rt, value)?;
            }
        } else if buffers::array_buffer(&value).is_some() {
            self.buffer(rt, value)?;
        } else if let Some(parts) = buffers::view_parts(rt, value)? {
            self.view(rt, value, parts)?;
        } else if structured_clone::is_class_instance(rt, value) {
            let (tag, items) = if structured_clone::is_message_port(rt, value)? {
                (MESSAGE_PORT_REFERENCE, self.carried.and_then(|carried| carried.ports))
            } else if !structured_clone::file_owner(rt, value, false)?.is_undefined() {
                (FILE_HANDLE_REFERENCE, self.carried.and_then(|carried| carried.files))
            } else {
                return Ok(false);
            };
            let Some(index) = items.and_then(|items| position(items, value)) else { return Err(clone_error(rt)) };
            self.u8(tag);
            self.u32(index);
        } else {
            return Err(clone_error(rt));
        }
        Ok(true)
    }

    /// An error: its kind by `name`, its own data `message` (as a string), `line`,
    /// `column` and `sourceURL`, and its `stack` when that is a string.
    fn error(&mut self, rt: &mut Rt, error: Value) -> PyResult<()> {
        let error_name = text_of(rt, error, "name")?;
        let kind = ERROR_KINDS.iter().position(|(_, shown)| same_ascii_case(error_name, shown)).unwrap_or(0);
        let message = match own_data(rt, error, "message")? {
            Some(raw) => Some(to_text(rt, raw)?),
            None => None,
        };
        let line = own_data(rt, error, "line")?.and_then(number_of).map_or(0, to_uint32);
        let column = own_data(rt, error, "column")?.and_then(number_of).map_or(0, to_uint32);
        let source_url = own_data(rt, error, "sourceURL")?.and_then(string_of);
        let key = name(rt, "stack")?;
        let stack = string_of(get_prop(rt, error, key)?);
        self.u8(ERROR_INSTANCE);
        self.u8(kind as u8);
        self.nullable(message);
        self.u32(line);
        self.u32(column);
        self.nullable(source_url);
        self.nullable(stack);
        Ok(())
    }

    /// An `ArrayBuffer` or `SharedArrayBuffer`: a reference, its index among the carried
    /// buffers, or its bytes.
    fn buffer(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        if buffers::with_buffer_bytes(&value, |_, _| ()).is_none() {
            return Err(clone_error(rt));
        }
        if self.seen(rt, value)? {
            return Ok(());
        }
        if let Some(carried) = self.carried {
            if buffers::array_buffer(&value).is_some_and(buffers::JsArrayBuffer::is_shared) {
                let shared = carried.shared.expect("serialize checked the carried arrays");
                self.u8(SHARED_ARRAY_BUFFER);
                self.u32(list::len(shared) as u32);
                return list::append(rt, shared, value);
            }
            let transfer = carried.transfer.expect("serialize checked the carried arrays");
            if let Some(index) = position(transfer, value) {
                self.u8(ARRAY_BUFFER_TRANSFER);
                self.u32(index);
                return Ok(());
            }
        }
        let out = &mut self.out;
        buffers::with_buffer_bytes(&value, |bytes, max| {
            if let Some(max) = max {
                out.push(RESIZABLE_ARRAY_BUFFER);
                out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                out.extend_from_slice(&(max as u64).to_le_bytes());
            } else {
                out.push(ARRAY_BUFFER);
                out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            }
            out.extend_from_slice(bytes);
        })
        .ok_or_else(|| clone_error(rt))
    }

    /// A typed array or `DataView` (`parts`: its geometry, `None` when out of bounds).
    fn view(&mut self, rt: &mut Rt, value: Value, parts: Option<ViewParts>) -> PyResult<()> {
        if let Some(&known) = self.objects.get(&value.to_bits()) {
            self.u8(OBJECT_REFERENCE);
            self.index(self.objects.len(), known);
            return Ok(());
        }
        let Some(parts) = parts else { return Err(clone_error(rt)) };
        let shift = parts.kind.map_or(0, ElemKind::shift);
        self.u8(ARRAY_BUFFER_VIEW);
        self.u8(parts.kind.map_or(0, |kind| kind as u8 + 1));
        self.u64(parts.byte_offset as u64);
        self.u64(parts.length.map_or(AUTO_LENGTH, |length| (length << shift) as u64));
        self.buffer(rt, parts.buffer)?;
        self.pool(rt, value)
    }

    /// Opens a container: writes its tag and returns its frame, or writes a reference and
    /// returns `None` when it was written before.
    fn open(&mut self, rt: &mut Rt, object: Value, depth: usize) -> PyResult<Option<WriteFrame>> {
        if depth > MAX_DEPTH {
            return Err(range_error(rt, "Maximum call stack size exceeded."));
        }
        if self.seen(rt, object)? {
            return Ok(None);
        }
        let mut frame = WriteFrame { object, phase: Phase::Named, index: 0, length: 0, snapshot: None, at: 0, marker: 0 };
        let is_map = collections::is_map(rt, object);
        if let Some(items) = js_array(rt, object) {
            frame.phase = Phase::Elements;
            frame.length = list::len(items);
            self.u8(ARRAY);
            self.u32(frame.length as u32);
        } else if is_map || collections::is_set(rt, object) {
            let entries = list::with_capacity(rt, 0)?;
            self.keep(rt, entries.value(rt))?;
            let mut cursor = Cursor::default();
            while let Some((key, item)) = collections::next_entry(rt, object, &mut cursor)? {
                list::append(rt, entries, key)?;
                if is_map {
                    list::append(rt, entries, item)?;
                }
            }
            frame.phase = Phase::Entries;
            frame.snapshot = Some(entries);
            frame.marker = if is_map { NON_MAP_PROPERTIES } else { NON_SET_PROPERTIES };
            self.u8(if is_map { MAP } else { SET });
        } else {
            let keys = own_keys(rt, object)?;
            self.keep(rt, keys.value(rt))?;
            frame.snapshot = Some(keys);
            self.u8(OBJECT);
        }
        Ok(Some(frame))
    }

    /// Writes the key of the frame's next member (an index or a name, after the markers
    /// that end a section) and returns its value; `None` once the frame is closed, its
    /// terminator written. A getter may have removed a member meanwhile: it is skipped.
    fn member(&mut self, rt: &mut Rt, frame: &mut WriteFrame) -> PyResult<Option<Value>> {
        loop {
            match frame.phase {
                Phase::Elements => {
                    let items = js_array(rt, frame.object).expect("an array frame writes a list");
                    while frame.index < frame.length {
                        let index = frame.index;
                        frame.index += 1;
                        if let Some(value) = lookup_array_index(rt, items, index)? {
                            self.u32(index as u32);
                            return Ok(Some(value));
                        }
                    }
                    let names = named_keys(rt, items)?;
                    if let Some(names) = names {
                        self.keep(rt, names.value(rt))?;
                        self.u32(NON_INDEX_PROPERTIES);
                    }
                    frame.snapshot = names;
                    frame.at = 0;
                    frame.phase = Phase::Named;
                }
                Phase::Entries => {
                    let entries = frame.snapshot.expect("a collection frame has its entries");
                    if let Some(value) = list::item_at(entries, frame.at) {
                        frame.at += 1;
                        return Ok(Some(value));
                    }
                    self.u8(frame.marker);
                    let keys = own_keys(rt, frame.object)?;
                    self.keep(rt, keys.value(rt))?;
                    frame.snapshot = Some(keys);
                    frame.at = 0;
                    frame.phase = Phase::Named;
                }
                Phase::Named => {
                    if let Some(keys) = frame.snapshot {
                        while let Some(key) = list::item_at(keys, frame.at) {
                            frame.at += 1;
                            let Some(property) = properties::reflect_own(rt, frame.object, key)? else { continue };
                            let value = property.read(rt, frame.object)?;
                            self.string(Gc::<Str>::downcast(key).expect("own keys are strings"));
                            return Ok(Some(value));
                        }
                    }
                    self.u32(TERMINATOR);
                    return Ok(None);
                }
            }
        }
    }
}

/// Appends the StringData of `text` written in full: its UTF-16 length, with [`LATIN1`]
/// when every unit fits a byte, then its units.
fn encode(out: &mut Vec<u8>, text: Gc<Str>) {
    if let Some(units) = string::narrow_units(&text) {
        out.extend_from_slice(&(units.len() as u32 | LATIN1).to_le_bytes());
        out.extend_from_slice(units);
    } else if let Some(units) = string::ucs2_units(&text) {
        if units.iter().all(|&unit| unit <= 0xff) {
            out.extend_from_slice(&(units.len() as u32 | LATIN1).to_le_bytes());
            out.extend(units.iter().map(|&unit| unit as u8));
        } else {
            out.extend_from_slice(&(units.len() as u32).to_le_bytes());
            out.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        }
    } else {
        let points = string::ucs4_units(&text).expect("a string is one, two or four bytes wide");
        if points.iter().all(|&point| point <= 0xff) {
            out.extend_from_slice(&(points.len() as u32 | LATIN1).to_le_bytes());
            out.extend(points.iter().map(|&point| point as u8));
            return;
        }
        let length: usize = points.iter().map(|&point| if point > 0xffff { 2 } else { 1 }).sum();
        out.extend_from_slice(&(length as u32).to_le_bytes());
        for &point in points {
            if point > 0xffff {
                let offset = point - 0x1_0000;
                out.extend_from_slice(&((0xd800 + (offset >> 10)) as u16).to_le_bytes());
                out.extend_from_slice(&((0xdc00 + (offset & 0x3ff)) as u16).to_le_bytes());
            } else {
                out.extend_from_slice(&(point as u16).to_le_bytes());
            }
        }
    }
}

/// The own enumerable names of the array `items` that are no array index, as a fresh list;
/// `None` when it has none.
fn named_keys(rt: &mut Rt, items: Gc<List>) -> PyResult<Option<Gc<List>>> {
    if list::js_properties(items).is_none() {
        return Ok(None);
    }
    let keys = own_keys(rt, items.value(rt))?;
    let names = list::with_capacity(rt, 0)?;
    for index in 0..list::len(keys) {
        let key = list::item_at(keys, index).expect("in-bounds key");
        if Gc::<Str>::downcast(key).is_some_and(|key| property_index(key).is_none()) {
            list::append(rt, names, key)?;
        }
    }
    Ok((list::len(names) > 0).then_some(names))
}

/// `String(object[key])`.
fn text_of(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Gc<Str>> {
    let key = name(rt, key)?;
    let raw = get_prop(rt, object, key)?;
    to_text(rt, raw)
}

/// `String(value)`.
fn to_text(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    let text = js_to_string(rt, value)?;
    Ok(Gc::<Str>::downcast(text).expect("ToString gives a string"))
}

/// `value` when it is a string.
fn string_of(value: Value) -> Option<Gc<Str>> {
    if value.is_str() { Gc::<Str>::downcast(value) } else { None }
}

/// The value of `object`'s own data property `key`, if it has one.
fn own_data(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Option<Value>> {
    let key = name(rt, key)?;
    Ok(properties::reflect_own(rt, object, key)?.filter(|property| !property.accessor()).map(properties::Property::value))
}

/// `ToUint32` of a number.
fn to_uint32(number: f64) -> u32 {
    if number.is_finite() { number.trunc().rem_euclid(4_294_967_296.0) as u32 } else { 0 }
}

/// Whether `text` lowercased is `shown` lowercased (`shown` is ASCII).
fn same_ascii_case(text: Gc<Str>, shown: &str) -> bool {
    string::len(text) == shown.len()
        && string::code_points(text).zip(shown.bytes()).all(|(point, byte)| u8::try_from(point).is_ok_and(|unit| unit.eq_ignore_ascii_case(&byte)))
}

// ---------------------------------------------------------------------------------------
// Reading.
// ---------------------------------------------------------------------------------------

/// Why reading stopped: the bytes are malformed, or rebuilding a value raised.
enum Fail {
    Malformed,
    Raised(Raised),
}

impl From<Raised> for Fail {
    fn from(raised: Raised) -> Self {
        Self::Raised(raised)
    }
}

type Read<T> = Result<T, Fail>;

/// What a container frame holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Index and value pairs, until the named properties start.
    Array,
    /// Name and value pairs.
    Object,
    /// Keys and values, until the named properties start.
    Map,
    /// Members, until the named properties start.
    Set,
}

/// A container being filled.
#[derive(Clone, Copy)]
struct ReadFrame {
    target: Value,
    kind: Kind,
    /// The pending element index, property name or `Map` key.
    key: Value,
    /// A `Map` key waits for its value.
    has_key: bool,
    /// An array's declared length, given to it once its elements are in.
    length: usize,
    /// A `Map`'s or `Set`'s table.
    table: Value,
}

/// What reading a frame's next member produced.
enum Step {
    Value(Value),
    /// A container, now the innermost frame.
    Opened,
    /// The frame's terminator.
    Closed,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    /// The string pool.
    strings: Gc<List>,
    /// The object pool.
    objects: Gc<List>,
    /// Roots the pending `Map` keys.
    kept: Gc<List>,
    carried: Option<Carried>,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Read<&'a [u8]> {
        let bytes = self.bytes.get(self.at..).and_then(|rest| rest.get(..count)).ok_or(Fail::Malformed)?;
        self.at += count;
        Ok(bytes)
    }

    fn chunk<const N: usize>(&mut self) -> Read<[u8; N]> {
        let (chunk, _) = self.bytes[self.at..].split_first_chunk::<N>().ok_or(Fail::Malformed)?;
        self.at += N;
        Ok(*chunk)
    }

    fn u8(&mut self) -> Read<u8> {
        Ok(self.chunk::<1>()?[0])
    }

    fn peek(&self) -> Read<u8> {
        self.bytes.get(self.at).copied().ok_or(Fail::Malformed)
    }

    fn u32(&mut self) -> Read<u32> {
        Ok(u32::from_le_bytes(self.chunk()?))
    }

    fn u64(&mut self) -> Read<u64> {
        Ok(u64::from_le_bytes(self.chunk()?))
    }

    fn f64(&mut self) -> Read<f64> {
        Ok(f64::from_bits(self.u64()?))
    }

    /// A u64 that must be a safe integer (a length or offset).
    fn size(&mut self) -> Read<usize> {
        let value = self.u64()?;
        if value > MAX_SAFE_INTEGER {
            return Err(Fail::Malformed);
        }
        Ok(value as usize)
    }

    /// A pool index, sized by the pool's current size.
    fn index(&mut self, size: usize) -> Read<usize> {
        Ok(if size <= 0xff {
            usize::from(self.u8()?)
        } else if size <= 0xffff {
            usize::from(u16::from_le_bytes(self.chunk()?))
        } else {
            self.u32()? as usize
        })
    }

    fn pool(&self, rt: &mut Rt, object: Value) -> Read<Value> {
        list::append(rt, self.objects, object)?;
        Ok(object)
    }

    fn object(&mut self) -> Read<Value> {
        let index = self.index(list::len(self.objects))?;
        list::item_at(self.objects, index).ok_or(Fail::Malformed)
    }

    /// StringData whose first word `word` was read already.
    fn string_from(&mut self, rt: &mut Rt, word: u32) -> Read<Value> {
        if word == STRING_POOL {
            let index = self.index(list::len(self.strings))?;
            return list::item_at(self.strings, index).ok_or(Fail::Malformed);
        }
        if word == TERMINATOR {
            return Err(Fail::Malformed);
        }
        let length = (word & !LATIN1) as usize;
        let text = if word & LATIN1 == 0 {
            let (units, _) = self.take(length * 2)?.as_chunks::<2>();
            let units: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
            from_utf16(rt, &units)?
        } else {
            string::from_latin1(rt, self.take(length)?)?
        };
        list::append(rt, self.strings, text)?;
        Ok(text)
    }

    fn string(&mut self, rt: &mut Rt) -> Read<Value> {
        let word = self.u32()?;
        self.string_from(rt, word)
    }

    fn nullable(&mut self, rt: &mut Rt) -> Read<Option<Value>> {
        match self.u8()? {
            0 => Ok(Some(self.string(rt)?)),
            1 => Ok(None),
            _ => Err(Fail::Malformed),
        }
    }

    fn bigint(&mut self, rt: &mut Rt) -> Read<Value> {
        let sign = match self.u8()? {
            0 => Sign::Plus,
            1 => Sign::Minus,
            _ => return Err(Fail::Malformed),
        };
        let words = self.u32()? as usize;
        // Little-endian words of little-endian bytes are the magnitude's little-endian bytes.
        let magnitude = BigInt::from_bytes_le(sign, self.take(words * 8)?);
        let value = int::from_big(rt, magnitude)?;
        Ok(bigint::from_int(rt, value)?)
    }

    /// The version header, then the value.
    fn read(&mut self, rt: &mut Rt) -> Read<Value> {
        if self.u32()? > VERSION {
            return Err(Fail::Malformed);
        }
        let mut stack: Vec<ReadFrame> = Vec::new();
        let mut value = self.one(rt, &mut stack)?;
        loop {
            if let Some(member) = value {
                let Some(frame) = stack.last_mut() else { return Ok(member) };
                self.deliver(rt, frame, member)?;
            }
            value = match self.advance(rt, &mut stack)? {
                Step::Value(member) => Some(member),
                Step::Opened => None,
                Step::Closed => {
                    let mut frame = stack.pop().expect("an open frame");
                    pad(rt, &mut frame)?;
                    Some(frame.target)
                }
            };
        }
    }

    /// Reads the innermost frame's next member up to its value.
    fn advance(&mut self, rt: &mut Rt, stack: &mut Vec<ReadFrame>) -> Read<Step> {
        let top = stack.len() - 1;
        loop {
            let frame = &mut stack[top];
            match frame.kind {
                Kind::Array => {
                    let index = self.u32()?;
                    if index == TERMINATOR {
                        return Ok(Step::Closed);
                    }
                    if index == NON_INDEX_PROPERTIES {
                        pad(rt, frame)?;
                        frame.kind = Kind::Object;
                        continue;
                    }
                    frame.key = int_value(i64::from(index));
                }
                Kind::Object => {
                    let word = self.u32()?;
                    if word == TERMINATOR {
                        return Ok(Step::Closed);
                    }
                    frame.key = self.string_from(rt, word)?;
                }
                Kind::Map | Kind::Set => {
                    let marker = if frame.kind == Kind::Map { NON_MAP_PROPERTIES } else { NON_SET_PROPERTIES };
                    if !frame.has_key && self.peek()? == marker {
                        self.at += 1;
                        frame.kind = Kind::Object;
                        continue;
                    }
                }
            }
            break;
        }
        Ok(match self.one(rt, stack)? {
            Some(value) => Step::Value(value),
            None => Step::Opened,
        })
    }

    /// Stores a finished member value into its frame.
    fn deliver(&self, rt: &mut Rt, frame: &mut ReadFrame, value: Value) -> Read<()> {
        match frame.kind {
            Kind::Array => {
                let items = Gc::<List>::exact(frame.target).expect("an array frame fills a list");
                set_index(rt, items, frame.key.as_int() as usize, value)?;
            }
            Kind::Object => {
                if let Some(storage) = Gc::<Dict>::exact(frame.target) {
                    properties::define_data(rt, storage, frame.key, value)?;
                } else {
                    let outcome = properties::define_own(rt, frame.target, frame.key, &Descriptor::plain(value))?;
                    properties::strict(rt, outcome)?;
                }
            }
            Kind::Map if !frame.has_key => {
                if value.is_heap() {
                    list::append(rt, self.kept, value)?;
                }
                frame.key = value;
                frame.has_key = true;
            }
            Kind::Map => {
                structured_clone::insert(rt, frame.table, frame.key, Some(value))?;
                frame.has_key = false;
            }
            Kind::Set => structured_clone::insert(rt, frame.table, value, None)?,
        }
        Ok(())
    }

    /// Pools a fresh container and makes it the innermost frame.
    fn open(&self, rt: &mut Rt, stack: &mut Vec<ReadFrame>, target: Value, kind: Kind, length: usize, table: Value) -> Read<Option<Value>> {
        if stack.len() >= MAX_DEPTH {
            return Err(Fail::Malformed);
        }
        self.pool(rt, target)?;
        stack.push(ReadFrame { target, kind, key: Value::UNDEFINED, has_key: false, length, table });
        Ok(None)
    }

    /// Reads one value: a terminal, or `None` after pushing a container's frame.
    fn one(&mut self, rt: &mut Rt, stack: &mut Vec<ReadFrame>) -> Read<Option<Value>> {
        let tag = self.u8()?;
        let value = match tag {
            ARRAY => {
                let length = self.u32()? as usize;
                // Every element takes at least five bytes; the rest are holes.
                let capacity = length.min((self.bytes.len() - self.at) / 5);
                let items = list::with_capacity(rt, capacity)?;
                return self.open(rt, stack, items.value(rt), Kind::Array, length, Value::UNDEFINED);
            }
            OBJECT => {
                let object = dict::new_dynamic_with_type(rt, rt.ty(objects::BuiltinType::Dict))?;
                return self.open(rt, stack, object.value(rt), Kind::Object, 0, Value::UNDEFINED);
            }
            MAP | SET => {
                let is_map = tag == MAP;
                let ty = registered(rt, if is_map { &JS_MAP_TYPE } else { &JS_SET_TYPE })?;
                let collection = instance::new(rt, ty)?;
                let table = structured_clone::new_table(rt, collection, is_map)?;
                let kind = if is_map { Kind::Map } else { Kind::Set };
                return self.open(rt, stack, collection, kind, 0, table);
            }
            UNDEFINED => Value::UNDEFINED,
            NULL => Value::NONE,
            INT => int_value(i64::from(self.u32()? as i32)),
            ZERO => int_value(0),
            ONE => int_value(1),
            FALSE => Value::FALSE,
            TRUE => Value::TRUE,
            DOUBLE => number_value(self.f64()?),
            DATE => {
                let time = self.f64()?;
                let ctor = registered(rt, &date::JS_DATE_TYPE)?.value(rt);
                let made = date::construct(rt, ctor, &[number_value(time)])?;
                let made = made.ok_or_else(|| rt.raise(Exc::SystemError, "Date construction declined"))?;
                self.pool(rt, made)?
            }
            STRING => self.string(rt)?,
            EMPTY_STRING => name(rt, "")?,
            REGEXP => {
                let source = self.string(rt)?;
                let flags = self.string(rt)?;
                let class = regexp::regexp_type(rt)?.value(rt);
                let Ok(made) = call::call(rt, class, &[source, flags], Value::NONE) else {
                    rt.clear_exception();
                    return Err(Fail::Malformed);
                };
                self.pool(rt, made)?
            }
            OBJECT_REFERENCE => self.object()?,
            MESSAGE_PORT_REFERENCE | FILE_HANDLE_REFERENCE => {
                let index = self.u32()? as usize;
                let carried = self.carried.ok_or(Fail::Malformed)?;
                let items = (if tag == MESSAGE_PORT_REFERENCE { carried.ports } else { carried.files }).ok_or(Fail::Malformed)?;
                if !list::has_own_index(items, index) { return Err(Fail::Malformed); }
                let item = list::item_at(items, index).ok_or(Fail::Malformed)?;
                let valid = if tag == MESSAGE_PORT_REFERENCE {
                    structured_clone::is_message_port(rt, item)?
                } else {
                    !structured_clone::file_owner(rt, item, false)?.is_undefined()
                };
                if !valid { return Err(Fail::Malformed); }
                item
            }
            ARRAY_BUFFER | RESIZABLE_ARRAY_BUFFER | SHARED_ARRAY_BUFFER | ARRAY_BUFFER_TRANSFER => self.buffer(rt, tag)?,
            ARRAY_BUFFER_VIEW => self.view(rt)?,
            // x2 has no primitive wrapper objects: `Object(primitive)` is a plain object.
            TRUE_OBJECT | FALSE_OBJECT | EMPTY_STRING_OBJECT => self.boxed(rt)?,
            STRING_OBJECT => {
                self.string(rt)?;
                self.boxed(rt)?
            }
            NUMBER_OBJECT => {
                self.f64()?;
                self.boxed(rt)?
            }
            BIGINT_OBJECT => {
                self.bigint(rt)?;
                self.boxed(rt)?
            }
            BIGINT => self.bigint(rt)?,
            DOM_EXCEPTION => {
                let message = self.string(rt)?;
                let error_name = self.string(rt)?;
                let ctor = registered(rt, &web::JS_DOM_EXCEPTION_TYPE)?.value(rt);
                let made = web::construct(rt, ctor, &[message, error_name])?;
                let made = made.ok_or_else(|| rt.raise(Exc::SystemError, "DOMException construction declined"))?;
                self.pool(rt, made)?
            }
            ERROR_INSTANCE => self.error(rt)?,
            _ => return Err(Fail::Malformed),
        };
        Ok(Some(value))
    }

    /// `Object(primitive)` of a boxed primitive, pooled.
    fn boxed(&self, rt: &mut Rt) -> Read<Value> {
        let object = dict::new(rt)?;
        self.pool(rt, object)
    }

    /// An `ArrayBuffer` or `SharedArrayBuffer` after its tag `tag`.
    fn buffer(&mut self, rt: &mut Rt, tag: u8) -> Read<Value> {
        let buffer = match tag {
            ARRAY_BUFFER => {
                let length = self.size()?;
                buffers::array_buffer_from_bytes(rt, self.take(length)?, None)?
            }
            RESIZABLE_ARRAY_BUFFER => {
                let length = self.size()?;
                let max = self.size()?;
                if length > max {
                    return Err(Fail::Malformed);
                }
                buffers::array_buffer_from_bytes(rt, self.take(length)?, Some(max))?
            }
            _ => {
                let shared = tag == SHARED_ARRAY_BUFFER;
                let carried = self.carried.and_then(|carried| if shared { carried.shared } else { carried.transfer });
                let list = carried.ok_or(Fail::Malformed)?;
                let index = self.u32()? as usize;
                if !list::has_own_index(list, index) {
                    return Err(Fail::Malformed);
                }
                let buffer = list::item_at(list, index).ok_or(Fail::Malformed)?;
                if !buffers::array_buffer(&buffer).is_some_and(|buffer| buffer.is_shared() == shared) {
                    return Err(Fail::Malformed);
                }
                buffer
            }
        };
        self.pool(rt, buffer)
    }

    /// A typed array or `DataView` after its tag.
    fn view(&mut self, rt: &mut Rt) -> Read<Value> {
        let subtag = self.u8()?;
        let kind = match subtag {
            0 => None,
            _ => Some(ElemKind::from_tag(subtag - 1).ok_or(Fail::Malformed)?),
        };
        let offset = self.size()?;
        let raw_length = self.u64()?;
        let buffer = match self.u8()? {
            tag @ (ARRAY_BUFFER | RESIZABLE_ARRAY_BUFFER | SHARED_ARRAY_BUFFER | ARRAY_BUFFER_TRANSFER) => self.buffer(rt, tag)?,
            OBJECT_REFERENCE => self.object()?,
            _ => return Err(Fail::Malformed),
        };
        let (available, resizable) =
            buffers::with_buffer_bytes(&buffer, |bytes, max| (bytes.len(), max.is_some())).ok_or(Fail::Malformed)?;
        let tracking = raw_length == AUTO_LENGTH;
        if (tracking && !resizable) || (!tracking && raw_length > MAX_SAFE_INTEGER) {
            return Err(Fail::Malformed);
        }
        let byte_length = if tracking { 0 } else { raw_length as usize };
        if offset > available || (!tracking && offset + byte_length > available) {
            return Err(Fail::Malformed);
        }
        let shift = kind.map_or(0, ElemKind::shift);
        let size = 1 << shift;
        if !offset.is_multiple_of(size) || !byte_length.is_multiple_of(size) {
            return Err(Fail::Malformed);
        }
        let args = [buffer, number_value(offset as f64), number_value((byte_length >> shift) as f64)];
        let args = if tracking { &args[..2] } else { &args[..] };
        let view = match kind {
            Some(kind) => {
                let class = registered(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])?;
                let made = buffers::construct_builtin(rt, class, args)?;
                made.ok_or_else(|| rt.raise(Exc::SystemError, "typed array construction declined"))?
            }
            None => {
                let class = registered(rt, &JS_DATA_VIEW_TYPE)?.value(rt);
                call::call(rt, class, args, Value::NONE)?
            }
        };
        self.pool(rt, view)
    }

    /// An `Error` after its tag: the constructor of its kind with its message, then its
    /// `line`, `column` and `sourceURL` as non-enumerable properties and its `stack`.
    fn error(&mut self, rt: &mut Rt) -> Read<Value> {
        let (class, _) = *ERROR_KINDS.get(usize::from(self.u8()?)).ok_or(Fail::Malformed)?;
        let message = self.nullable(rt)?;
        let line = self.u32()?;
        let column = self.u32()?;
        let source_url = self.nullable(rt)?;
        let stack = self.nullable(rt)?;
        let class = registered(rt, class)?.value(rt);
        let error = match message {
            Some(message) => call::call(rt, class, &[message], Value::NONE)?,
            None => call::call(rt, class, &[], Value::NONE)?,
        };
        if line != 0 {
            hide(rt, error, "line", int_value(i64::from(line)))?;
        }
        if column != 0 {
            hide(rt, error, "column", int_value(i64::from(column)))?;
        }
        if let Some(source_url) = source_url {
            hide(rt, error, "sourceURL", source_url)?;
        }
        if let Some(stack) = stack {
            let key = name(rt, "stack")?;
            set_prop(rt, error, key, stack)?;
        }
        self.pool(rt, error)
    }
}

/// Gives an array frame's list its declared length once its elements are in (indices past
/// the last one read stay absent), once.
fn pad(rt: &mut Rt, frame: &mut ReadFrame) -> PyResult<()> {
    if let Some(items) = Gc::<List>::exact(frame.target)
        && list::len(items) < frame.length
    {
        resize_list(rt, items, frame.length)?;
    }
    frame.length = 0;
    Ok(())
}

/// Defines `object[key] = value` as a non-enumerable property.
fn hide(rt: &mut Rt, object: Value, key: &'static str, value: Value) -> PyResult<()> {
    let key = name(rt, key)?;
    let outcome = properties::define_own(rt, object, key, &Descriptor::hidden(value))?;
    properties::strict(rt, outcome)
}
