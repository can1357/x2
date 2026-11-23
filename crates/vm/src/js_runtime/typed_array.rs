//! Fixed-length Number TypedArrays. Construction from another view copies rather than
//! sharing: `ArrayBuffer`, `DataView`, shared/resizable/detachable storage, and `subarray`
//! are not part of this runtime. No Python buffer or sequence slots handle JS indices.

use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
use std::alloc::{Layout, alloc_zeroed};

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, container, instance,
    native, typeops,
};

use super::collections::{is_map, is_set};
use super::ops_helpers::{
    chain_lookup, get_elem, get_prop, is_primitive, lookup_array_index, number_of, number_text,
    to_primitive,
};
use super::{
    JS_OBJECT_PROTO_KEY, TypeKey, arg, int_value, js_to_int32_f64, js_to_number, js_to_string,
    name, new_proto_dict_rt, new_str, number_value, put, range_error, registered, state_rt,
    str_is, type_error, type_namespace, type_rt, vm_of,
};

/// Element representations of Number TypedArrays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ElementKind {
    /// Signed byte, with integer writes reduced modulo 256.
    Int8,
    /// Unsigned byte, with integer writes reduced modulo 256.
    Uint8,
    /// Unsigned byte, clamped to 0–255 and rounded to nearest, ties to even.
    Uint8Clamped,
    /// Signed 16-bit integer.
    Int16,
    /// Unsigned 16-bit integer.
    Uint16,
    /// Signed 32-bit integer.
    Int32,
    /// Unsigned 32-bit integer.
    Uint32,
    /// IEEE 754 binary32, rounded on write and widened on read.
    Float32,
    /// IEEE 754 binary64.
    Float64,
}

static TYPES: [(ElementKind, TypeKey); 9] = [
    (ElementKind::Int8, TypeKey::new("Int8Array")),
    (ElementKind::Uint8, TypeKey::new("Uint8Array")),
    (ElementKind::Uint8Clamped, TypeKey::new("Uint8ClampedArray")),
    (ElementKind::Int16, TypeKey::new("Int16Array")),
    (ElementKind::Uint16, TypeKey::new("Uint16Array")),
    (ElementKind::Int32, TypeKey::new("Int32Array")),
    (ElementKind::Uint32, TypeKey::new("Uint32Array")),
    (ElementKind::Float32, TypeKey::new("Float32Array")),
    (ElementKind::Float64, TypeKey::new("Float64Array")),
];
static ITER_TYPE: TypeKey = TypeKey::new("js.TypedArrayIterator");
const EXPANDOS: u32 = 0;
const ITER_ARRAY: u32 = 0;
const ITER_INDEX: u32 = 1;
const MAX_INDEX: f64 = 9_007_199_254_740_991.0;

impl ElementKind {
    /// The number of bytes per element.
    pub const fn byte_width(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 => 8,
        }
    }
}

struct Storage {
    kind: ElementKind,
    len: usize,
    bytes: Box<UnsafeCell<[u8]>>,
}

// SAFETY: the owned bytes do not contain GC references, and dropping them only frees memory.
unsafe impl native::NativeObject for Storage {
    fn external_bytes(&self) -> usize {
        self.bytes.get().len()
    }
}

impl Storage {
    fn new(rt: &mut Rt, kind: ElementKind, len: usize) -> PyResult<Self> {
        let size = len.checked_mul(kind.byte_width())
            .and_then(|bytes| Layout::array::<u8>(bytes).ok())
            .ok_or_else(|| range_error(rt, "Invalid typed array length"))?;
        let data = if size.size() == 0 {
            NonNull::<u8>::dangling().as_ptr()
        } else {
            // SAFETY: the layout is nonzero and all-zero bytes are initialized.
            let data = unsafe { alloc_zeroed(size) };
            if data.is_null() {
                return Err(range_error(rt, "Invalid typed array length"));
            }
            data
        };
        let slice = ptr::slice_from_raw_parts_mut(data, size.size());
        // SAFETY: UnsafeCell is transparent over [u8]; the box takes ownership
        // of the exactly-sized, initialized allocation (or an empty slice).
        let bytes = unsafe { Box::from_raw(slice as *mut UnsafeCell<[u8]>) };
        Ok(Self { kind, len, bytes })
    }
}

/// An exact typed view, borrowed from a rooted receiver. The byte window is private
/// and never moves or resizes. No operation here allocates or calls guest code.
#[derive(Clone, Copy)]
pub struct TypedArray<'a>(&'a Storage);

impl TypedArray<'_> {
    /// The kind associated with the exact registered class.
    pub const fn kind(self) -> ElementKind {
        self.0.kind
    }

    /// Number of elements in the fixed view.
    pub const fn len(self) -> usize {
        self.0.len
    }

    /// Whether the view has no elements.
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Loads a JS Number, or `undefined` past the end.
    #[inline]
    pub fn load(self, index: usize) -> Value {
        if index >= self.len() {
            return Value::UNDEFINED;
        }
        // SAFETY: the checked element lies wholly within the fixed buffer.
        // All bit patterns are valid, and the byte buffer need not be aligned.
        unsafe {
            let data = self.0.bytes.get().cast::<u8>().add(index * self.kind().byte_width());
            match self.kind() {
                ElementKind::Int8 => int_value(i64::from(data.cast::<i8>().read())),
                ElementKind::Uint8 | ElementKind::Uint8Clamped => int_value(i64::from(data.read())),
                ElementKind::Int16 => int_value(i64::from(data.cast::<i16>().read_unaligned())),
                ElementKind::Uint16 => int_value(i64::from(data.cast::<u16>().read_unaligned())),
                ElementKind::Int32 => int_value(i64::from(data.cast::<i32>().read_unaligned())),
                ElementKind::Uint32 => int_value(i64::from(data.cast::<u32>().read_unaligned())),
                ElementKind::Float32 => number_value(f64::from(data.cast::<f32>().read_unaligned())),
                ElementKind::Float64 => number_value(data.cast::<f64>().read_unaligned()),
            }
        }
    }

    /// Applies the element's numeric conversion and stores in-bounds only.
    #[inline]
    pub fn store_number(self, index: usize, number: f64) {
        if index >= self.len() {
            return;
        }
        // SAFETY: the checked element lies wholly within the fixed buffer. UnsafeCell
        // permits mutation and no reference aliases its individual bytes.
        unsafe {
            let data = self.0.bytes.get().cast::<u8>().add(index * self.kind().byte_width());
            match self.kind() {
                ElementKind::Int8 | ElementKind::Uint8 => data.write(int_bits(number) as u8),
                ElementKind::Uint8Clamped => data.write(number.round_ties_even() as u8),
                ElementKind::Int16 | ElementKind::Uint16 => data.cast::<u16>().write_unaligned(int_bits(number) as u16),
                ElementKind::Int32 | ElementKind::Uint32 => data.cast::<i32>().write_unaligned(int_bits(number)),
                ElementKind::Float32 => data.cast::<f32>().write_unaligned(number as f32),
                ElementKind::Float64 => data.cast::<f64>().write_unaligned(number),
            }
        }
    }
}

#[inline]
fn int_bits(number: f64) -> i32 {
    // A safe broad conversion leaves just the low bits; huge inputs need full modulo.
    if number.abs() < 9_223_372_036_854_775_808.0 {
        number as i64 as i32
    } else {
        js_to_int32_f64(number)
    }
}

/// Guards the fixed native payload only. For use after an existing exact-class guard;
/// ordinary JS dispatch should use [`exact`] instead.
#[inline]
pub fn storage_view(value: &Value) -> Option<TypedArray<'_>> {
    native::get::<Storage>(value).map(TypedArray)
}

/// Returns the fixed native view only after guarding the payload and its exact class.
#[inline]
pub fn exact<'a>(rt: &Rt, value: &'a Value) -> Option<TypedArray<'a>> {
    let view = storage_view(value)?;
    let ty = type_rt(rt, &TYPES[view.kind() as usize].1)?;
    (rt.type_of(*value).as_ptr() == ty.as_ptr()).then_some(view)
}

/// Callback-free `ToNumber` for the immediate JS inputs a trace can guard.
#[inline]
pub fn number_no_callback(value: Value) -> Option<f64> {
    if let Some(number) = number_of(value) {
        Some(number)
    } else if value.is_bool() {
        Some(f64::from(u8::from(value.as_bool())))
    } else if value.is_none() {
        Some(0.0)
    } else if value.is_undefined() {
        Some(f64::NAN)
    } else {
        None
    }
}

fn element_number(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if let Some(number) = number_no_callback(value) {
        return Ok(number);
    }
    let primitive = to_primitive(rt, value, false)?;
    if primitive.is_bigint() {
        return Err(type_error(rt, "Cannot convert a BigInt value to a number"));
    }
    js_to_number(rt, primitive)
}

fn index_of(number: f64) -> Option<usize> {
    (number >= 0.0 && number < usize::MAX as f64 && number.trunc() == number)
        .then_some(number as usize)
}

/// Classifies a Number property key without conversion callbacks. The outer `None` is a
/// non-Number key; the inner `None` is a numeric key that cannot be a valid index.
/// Numeric `-0` first converts to the property name `"0"`, unlike a literal `"-0"` key.
#[inline]
pub fn numeric_index(value: Value) -> Option<Option<usize>> {
    if value.is_int() {
        return Some(usize::try_from(value.as_int()).ok());
    }
    value.is_float().then(|| index_of(value.as_f64()))
}

/// CanonicalNumericIndexString; noncanonical spellings are ordinary named properties.
fn string_index(value: Value) -> Option<Option<usize>> {
    let text = Gc::<Str>::exact(value)?;
    // The shortest decimal representation of any Number needs fewer than 32 characters.
    let mut ascii = [0_u8; 32];
    let len = string::len(text);
    if len == 0 || len > ascii.len() {
        return None;
    }
    for (dst, cp) in ascii.iter_mut().zip(string::code_points(text)) {
        *dst = u8::try_from(cp).ok()?;
    }
    let bytes = &ascii[..len];
    if bytes == b"-0" {
        return Some(None);
    }
    if !matches!(bytes[0], b'0'..=b'9' | b'-' | b'I' | b'N') {
        return None;
    }
    if bytes[0].is_ascii_digit() && (bytes[0] != b'0' || len == 1) && len <= 15 {
        let mut index = 0_u64;
        if bytes.iter().all(|&byte| {
            if byte.is_ascii_digit() {
                index = index * 10 + u64::from(byte - b'0');
                true
            } else {
                false
            }
        }) {
            return Some(usize::try_from(index).ok());
        }
    }
    let text = core::str::from_utf8(bytes).ok()?;
    let number = text.parse::<f64>().ok()?;
    (number_text(number, &mut [0; 64]) == text).then(|| index_of(number))
}

enum Property {
    Index(Option<usize>),
    Named(Value),
}

fn property(rt: &mut Rt, key: Value) -> PyResult<Property> {
    if let Some(index) = numeric_index(key) {
        return Ok(Property::Index(index));
    }
    let key = js_to_string(rt, key)?;
    Ok(match string_index(key) {
        Some(index) => Property::Index(index),
        None => Property::Named(key),
    })
}

fn expando(rt: &Rt, receiver: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::exact(instance::field(rt, receiver, EXPANDOS))
}

fn metadata(view: TypedArray<'_>, key: Value) -> Option<Value> {
    let text = Gc::<Str>::exact(key)?;
    let width = view.kind().byte_width();
    if str_is(text, "length") {
        Some(int_value(view.len() as i64))
    } else if str_is(text, "byteLength") {
        Some(int_value((view.len() * width) as i64))
    } else if str_is(text, "byteOffset") {
        Some(int_value(0))
    } else {
        None
    }
}

fn prototype(rt: &mut Rt, view: TypedArray<'_>) -> PyResult<Value> {
    let ty = registered(rt, &TYPES[view.kind() as usize].1)?;
    let key = name(rt, "prototype")?;
    Ok(dict::lookup(rt, type_namespace(ty), key)?.unwrap_or(Value::UNDEFINED))
}

/// A hit (including `undefined`) for any property of an exact TypedArray.
pub(super) fn get_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Value>> {
    let Some(view) = exact(rt, &receiver) else { return Ok(None) };
    let key = match property(rt, key)? {
        Property::Index(index) => return Ok(Some(index.map_or(Value::UNDEFINED, |index| view.load(index)))),
        Property::Named(key) => key,
    };
    if let Some(value) = metadata(view, key) {
        return Ok(Some(value));
    }
    if let Some(storage) = expando(rt, receiver)
        && let Some(value) = dict::lookup(rt, storage, key)?
    {
        return Ok(Some(value));
    }
    let proto = prototype(rt, view)?;
    Ok(Some(chain_lookup(rt, proto, key)?.unwrap_or(Value::UNDEFINED)))
}

/// Handles every exact TypedArray write. Even invalid numeric indices perform ToNumber
/// before silently declining the store, so errors and coercion side effects are preserved.
pub(super) fn set_property(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(view) = exact(rt, &receiver) else { return Ok(false) };
    let key = match property(rt, key)? {
        Property::Index(index) => {
            let number = element_number(rt, value)?;
            if let Some(index) = index {
                view.store_number(index, number);
            }
            return Ok(true);
        }
        Property::Named(key) => key,
    };
    if metadata(view, key).is_some() || Gc::<Str>::exact(key).is_some_and(|s| str_is(s, "BYTES_PER_ELEMENT")) {
        return Ok(true);
    }
    if let Some(storage) = expando(rt, receiver) {
        dict::setitem(rt, storage, key, value)?;
    } else {
        rooted(rt, 3, |rt, roots| {
            roots.set(0, receiver);
            roots.set(1, key);
            roots.set(2, value);
            let storage = dict::new(rt)?;
            instance::set_field(rt, receiver, EXPANDOS, storage);
            let storage = Gc::<Dict>::exact(storage).expect("fresh expando dictionary");
            dict::setitem(rt, storage, key, value)
        })?;
    }
    Ok(true)
}

pub(super) fn has_property(rt: &mut Rt, receiver: Value, key: Value, own: bool) -> PyResult<Option<bool>> {
    let Some(view) = exact(rt, &receiver) else { return Ok(None) };
    let key = match property(rt, key)? {
        Property::Index(index) => return Ok(Some(index.is_some_and(|index| index < view.len()))),
        Property::Named(key) => key,
    };
    if let Some(storage) = expando(rt, receiver)
        && dict::contains(rt, storage, key)?
    {
        return Ok(Some(true));
    }
    if own {
        return Ok(Some(false));
    }
    let proto = prototype(rt, view)?;
    Ok(Some(metadata(view, key).is_some() || chain_lookup(rt, proto, key)?.is_some()))
}

pub(super) fn delete_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<bool>> {
    let Some(view) = exact(rt, &receiver) else { return Ok(None) };
    let key = match property(rt, key)? {
        Property::Index(index) => return Ok(Some(index.is_none_or(|index| index >= view.len()))),
        Property::Named(key) => key,
    };
    if let Some(storage) = expando(rt, receiver)
        && dict::contains(rt, storage, key)?
    {
        dict::delitem(rt, storage, key)?;
    }
    Ok(Some(true))
}

/// Enumerates numeric own keys first and insertion-ordered expandos afterward.
pub(super) fn append_own_keys(rt: &mut Rt, receiver: Value, out: Gc<List>) -> PyResult<bool> {
    let Some(view) = exact(rt, &receiver) else { return Ok(false) };
    for index in 0..view.len() {
        let key = new_str(rt, &index.to_string())?;
        list::append(rt, out, key)?;
    }
    if let Some(storage) = expando(rt, receiver) {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
            list::append(rt, out, key)?;
        }
    }
    Ok(true)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: requires_new }),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
];
static ITER_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iter_next)),
];

fn requires_new(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(type_error(rt, "TypedArray constructor requires 'new'"))
}

fn iter(rt: &mut Rt, receiver: Value) -> PyResult<Value> {
    let ty = registered(rt, &ITER_TYPE)?;
    let result = instance::new(rt, ty)?;
    instance::set_field(rt, result, ITER_ARRAY, receiver);
    instance::set_field(rt, result, ITER_INDEX, int_value(0));
    Ok(result)
}

fn iter_self(_: &mut Rt, receiver: Value) -> PyResult<Value> {
    Ok(receiver)
}

fn iter_next(rt: &mut Rt, receiver: Value) -> PyResult<Value> {
    let array = instance::field(rt, receiver, ITER_ARRAY);
    if let Some(view) = exact(rt, &array) {
        let index = number_of(instance::field(rt, receiver, ITER_INDEX)).unwrap_or(0.0) as usize;
        if index < view.len() {
            instance::set_field(rt, receiver, ITER_INDEX, int_value((index + 1) as i64));
            return Ok(view.load(index));
        }
        instance::set_field(rt, receiver, ITER_ARRAY, Value::NONE);
    }
    Err(rt.raise(Exc::StopIteration, ""))
}

pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let iterator = typeops::new_static_type(rt, &typeops::StaticTypeSpec {
        name: "TypedArrayIterator", module: "js", doc: None, layout: instance::layout(2),
        flags: TypeFlags::NONE, methods: ITER_METHODS,
    }, &[base])?;
    vm_of(rt).register_type(&ITER_TYPE, iterator);
    for (kind, key) in &TYPES {
        let ty = typeops::new_static_type(rt, &typeops::StaticTypeSpec {
            name: key.name(), module: "js", doc: None, layout: native::layout(1),
            flags: TypeFlags::NONE, methods: METHODS,
        }, &[base])?;
        vm_of(rt).register_type(key, ty);
        let class = ty.value(rt);
        let namespace = type_namespace(ty);
        let object_proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
        let proto = new_proto_dict_rt(rt, object_proto)?;
        // Publish the prototype before the following allocating dictionary writes.
        put(rt, namespace, "prototype", proto)?;
        let proto = Gc::<Dict>::downcast(proto).expect("TypedArray prototype dict");
        put(rt, proto, "constructor", class)?;
        let width = int_value(kind.byte_width() as i64);
        put(rt, proto, "BYTES_PER_ELEMENT", width)?;
        put(rt, namespace, "BYTES_PER_ELEMENT", width)?;
        put(rt, globals, key.name(), class)?;
    }
    Ok(())
}

/// `new` distinguishes a constructor call from calling the class as an ordinary function.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(ty) = Gc::<Type>::downcast(ctor) else { return Ok(None) };
    let Some((kind, _)) = TYPES.iter().find(|(_, key)| type_rt(rt, key).is_some_and(|t| t.as_ptr() == ty.as_ptr()))
    else { return Ok(None) };
    let kind = *kind;
    let source = arg(args, 0);
    rooted(rt, 3, |rt, roots| {
        roots.set(0, source);
        if let Some(source_view) = exact(rt, &source) {
            let result = Storage::new(rt, kind, source_view.len())?;
            if kind == source_view.kind() {
                // SAFETY: matching kind and length give two disjoint, equally-sized buffers.
                unsafe {
                    ptr::copy_nonoverlapping(
                        source_view.0.bytes.get().cast::<u8>(),
                        result.bytes.get().cast::<u8>(),
                        result.bytes.get().len(),
                    );
                }
            } else {
                for index in 0..source_view.len() {
                    TypedArray(&result).store_number(index, number_of(source_view.load(index)).expect("in-bounds number"));
                }
            }
            return native::alloc(rt, ty, result).map(Some);
        }
        if is_primitive(source) {
            let number = element_number(rt, source)?;
            let number = if number.is_nan() { 0.0 } else { number.trunc() };
            if !(0.0..=MAX_INDEX).contains(&number) || number >= usize::MAX as f64 {
                return Err(range_error(rt, "Invalid typed array length"));
            }
            let result = Storage::new(rt, kind, number as usize)?;
            return native::alloc(rt, ty, result).map(Some);
        }
        let items = if let Some(items) = Gc::<List>::exact(source) {
            // A hole can invoke an inherited getter. Read the live array as an iterator
            // would, capturing the complete set of results before numeric coercion.
            if list::has_holes(items) {
                let snapshot = list::with_capacity(rt, list::len(items))?;
                roots.set(1, snapshot.value(rt));
                let mut index = 0;
                while index < list::len(items) {
                    let value = lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED);
                    roots.set(2, value);
                    list::append(rt, snapshot, value)?;
                    index += 1;
                }
                Some(snapshot)
            } else {
                // Array iteration runs before any element coercions. Materialize a snapshot
                // only when a conversion could call guest code and mutate the source list.
                // SAFETY: only this scan and the non-callback allocation in from_slice run
                // while the slice is borrowed; the source is explicitly rooted above.
                let elements = unsafe { list::items_slice(&items) };
                if elements.iter().any(|&value| !is_primitive(value)) {
                    let snapshot = list::from_slice(rt, elements)?;
                    roots.set(1, snapshot);
                    Gc::<List>::exact(snapshot)
                } else {
                    Some(items)
                }
            }
        } else if is_map(rt, source) || is_set(rt, source) || crate::generator::AnyGen::downcast(source).is_some() {
            let iterator = container::iter(rt, source)?;
            roots.set(1, iterator);
            let items = list::with_capacity(rt, 0)?;
            roots.set(2, items.value(rt));
            while let Some(value) = container::next(rt, iterator)? {
                list::append(rt, items, value)?;
            }
            Some(items)
        } else {
            None
        };
        let len = if let Some(items) = items {
            list::len(items)
        } else {
            let key = name(rt, "length")?;
            let length = get_prop(rt, source, key)?;
            let number = element_number(rt, length)?;
            let number = if number.is_nan() { 0.0 } else { number.clamp(0.0, MAX_INDEX) };
            if number >= usize::MAX as f64 {
                return Err(range_error(rt, "Invalid typed array length"));
            }
            number as usize
        };
        let result = Storage::new(rt, kind, len)?;
        for index in 0..len {
            let element = if let Some(items) = items {
                list::item_at(items, index).expect("fixed source snapshot")
            } else {
                get_elem(rt, source, int_value(index as i64))?
            };
            let number = element_number(rt, element)?;
            TypedArray(&result).store_number(index, number);
        }
        native::alloc(rt, ty, result).map(Some)
    })
}
