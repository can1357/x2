//! `DataView`: explicit-endianness element access over an `ArrayBuffer` (big-endian by
//! default), sharing the buffer's cell with every other view.

use abi::Value;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::dict::Dict;
use objects::typeobj::Type;
use objects::{Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt, TypeFlags, native, typeops};

use super::element::{self, ElemKind, to_index, to_integer_or_infinity};
use super::{
    BUFFER_RESIZABLE, CellLease, JS_DATA_VIEW_TYPE, JsDataView, ViewCore, ViewPlan, array_buffer,
    data_view,
};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{arg, int_value, put, range_error, registered, type_error, vm_of};

/// The `kind` byte of a `DataView` (not an element kind).
const DATA_VIEW_KIND: u8 = 0xFF;

/// Creates `DataView` and adds it to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "DataView",
            module: "js",
            doc: Some("A low-level view of an ArrayBuffer with explicit byte order."),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    ty.buffer.set(Some(&PROCS));
    vm_of(rt).register_type(&JS_DATA_VIEW_TYPE, ty);
    let class = ty.value(rt);
    put(rt, globals, "DataView", class)
}

/// Defines `get<Kind>`/`set<Kind>` bodies for each element kind.
macro_rules! accessors {
    ($($get:ident, $set:ident, $kind:expr;)*) => {
        $(
            fn $get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
                view_get(rt, this, args, $kind)
            }
            fn $set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
                view_set(rt, this, args, $kind, stringify!($set))
            }
        )*
    };
}

accessors! {
    get_int8, set_int8, ElemKind::I8;
    get_uint8, set_uint8, ElemKind::U8;
    get_int16, set_int16, ElemKind::I16;
    get_uint16, set_uint16, ElemKind::U16;
    get_int32, set_int32, ElemKind::I32;
    get_uint32, set_uint32, ElemKind::U32;
    get_float16, set_float16, ElemKind::F16;
    get_float32, set_float32, ElemKind::F32;
    get_float64, set_float64, ElemKind::F64;
    get_big_int64, set_big_int64, ElemKind::BigI64;
    get_big_uint64, set_big_uint64, ElemKind::BigU64;
}

/// A method taking `this` and any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// The accessor performs its own JS brand check before converting arguments.
const fn accessor(
    name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>, kind: Intrinsic, length: u16,
) -> MethodDef {
    method(name, f).with_any_receiver().as_intrinsic(kind).with_js_length(length)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: view_new }),
    method("__init__", view_init),
    MethodDef::getter("buffer", get_buffer),
    MethodDef::getter("byteLength", get_byte_length),
    MethodDef::getter("byteOffset", get_byte_offset),
    accessor("getInt8", get_int8, Intrinsic::DataViewGetInt8, 1),
    accessor("setInt8", set_int8, Intrinsic::DataViewSetInt8, 2),
    accessor("getUint8", get_uint8, Intrinsic::DataViewGetUint8, 1),
    accessor("setUint8", set_uint8, Intrinsic::DataViewSetUint8, 2),
    accessor("getInt16", get_int16, Intrinsic::DataViewGetInt16, 1),
    accessor("setInt16", set_int16, Intrinsic::DataViewSetInt16, 2),
    accessor("getUint16", get_uint16, Intrinsic::DataViewGetUint16, 1),
    accessor("setUint16", set_uint16, Intrinsic::DataViewSetUint16, 2),
    accessor("getInt32", get_int32, Intrinsic::DataViewGetInt32, 1),
    accessor("setInt32", set_int32, Intrinsic::DataViewSetInt32, 2),
    accessor("getUint32", get_uint32, Intrinsic::DataViewGetUint32, 1),
    accessor("setUint32", set_uint32, Intrinsic::DataViewSetUint32, 2),
    accessor("getFloat16", get_float16, Intrinsic::DataViewGetFloat16, 1),
    accessor("setFloat16", set_float16, Intrinsic::DataViewSetFloat16, 2),
    accessor("getFloat32", get_float32, Intrinsic::DataViewGetFloat32, 1),
    accessor("setFloat32", set_float32, Intrinsic::DataViewSetFloat32, 2),
    accessor("getFloat64", get_float64, Intrinsic::DataViewGetFloat64, 1),
    accessor("setFloat64", set_float64, Intrinsic::DataViewSetFloat64, 2),
    accessor("getBigInt64", get_big_int64, Intrinsic::DataViewGetBigInt64, 1),
    accessor("setBigInt64", set_big_int64, Intrinsic::DataViewSetBigInt64, 2),
    accessor("getBigUint64", get_big_uint64, Intrinsic::DataViewGetBigUint64, 1),
    accessor("setBigUint64", set_big_uint64, Intrinsic::DataViewSetBigUint64, 2),
    MethodDef::method("__repr__", NativeFn::NoArgs(view_repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer)),
];

/// The unbound native method of a pristine exact `DataView`, pinned by its class version.
pub fn method_plan(rt: &mut Rt, receiver: Value, key: Value) -> Option<(u32, Value)> {
    use objects::attrs::{MethodPlan, ShadowCheck};
    use objects::descr::{NativeEntry, native_entry};

    let view = super::builtin_data_view(rt, &receiver)?;
    let class = rt.type_of(receiver);
    if view.expandos().is_some() || crate::js_runtime::class_prototype::reparented(rt, class) {
        return None;
    }
    let MethodPlan::Method { type_version, function, shadow: ShadowCheck::None } =
        objects::attrs::probe_method(rt, receiver, key).ok()? else { return None };
    let NativeEntry::Unbound { owner, def } = native_entry(function)? else { return None };
    (type_version != 0 && owner == class && def.intrinsic.is_some()).then_some((type_version, function))
}

/// The `DataView` receiver.
fn this_view<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a JsDataView> {
    data_view(this).ok_or_else(|| type_error(rt, "Receiver of DataView method must be a DataView"))
}

/// The view `new DataView(buffer, byteOffset, byteLength)` resolves to.
fn construct(rt: &mut Rt, args: &[Value]) -> PyResult<ViewPlan> {
    let buffer = arg(args, 0);
    if array_buffer(&buffer).is_none() {
        return Err(type_error(rt, "First argument to DataView constructor must be an ArrayBuffer"));
    }
    let offset = to_index(rt, arg(args, 1), "DataView offset")?;
    let length = arg(args, 2);
    let requested = if length.is_undefined() { None } else { Some(to_index(rt, length, "DataView length")?) };
    let payload = array_buffer(&buffer).expect("checked ArrayBuffer");
    let cell = payload.cell.rc();
    if cell.is_detached() {
        return Err(type_error(rt, "Cannot perform DataView constructor on a detached ArrayBuffer"));
    }
    let available = cell.byte_len();
    if offset > available {
        return Err(range_error(rt, format_args!("Start offset {offset} is outside the bounds of the buffer")));
    }
    let length = match requested {
        None if payload.has(BUFFER_RESIZABLE) => None,
        None => Some(available - offset),
        Some(length) => {
            if offset.checked_add(length).is_none_or(|end| end > available) {
                return Err(range_error(rt, format_args!("Invalid DataView length {length}")));
            }
            Some(length)
        }
    };
    Ok(ViewPlan { buffer, cell, byte_offset: offset, length, readonly: payload.is_readonly() })
}

/// `DataView.__new__`: the whole construction for the builtin class; a pending payload for
/// a subclass, whose constructor's `super(…)` call reaches [`view_init`].
fn view_new(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).ok_or_else(|| type_error(rt, "DataView.__new__ expects a class"))?;
    if registered(rt, &JS_DATA_VIEW_TYPE)? != class {
        return native::alloc(rt, class, JsDataView::with_core(ViewCore::pending(DATA_VIEW_KIND)));
    }
    let plan = construct(rt, args)?;
    native::alloc(rt, class, JsDataView::with_core(ViewCore::new(DATA_VIEW_KIND, 0, plan)))
}

/// `DataView.__init__`: runs the base constructor of a pending subclass instance once.
fn view_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(view) = data_view(&this) else {
        return Ok(Value::NONE);
    };
    if !view.core.is_pending() {
        return Ok(Value::NONE);
    }
    let plan = construct(rt, args)?;
    view.core.init(rt, this, 0, plan);
    Ok(Value::NONE)
}

fn get_buffer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_view(rt, &this)?.core.buffer.get())
}

fn get_byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = this_view(rt, &this)?;
    let Some((_, length)) = view.core.bounds(0) else {
        return Err(type_error(rt, "Cannot perform DataView.prototype.byteLength on a detached ArrayBuffer"));
    };
    Ok(int_value(length as i64))
}

fn get_byte_offset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = this_view(rt, &this)?;
    if view.core.bounds(0).is_none() {
        return Err(type_error(rt, "Cannot perform DataView.prototype.byteOffset on a detached ArrayBuffer"));
    }
    Ok(int_value(view.core.byte_offset.get() as i64))
}

/// The JS method name of an accessor body (`get_big_uint64` → `getBigUint64`).
fn method_name(body: &str) -> String {
    let mut name = String::with_capacity(body.len());
    let mut upper = false;
    for c in body.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            name.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            name.push(c);
        }
    }
    name
}

/// The accessor's `ToIndex`, with distinct range errors before any memory check.
fn access_index(rt: &mut Rt, value: Value) -> PyResult<usize> {
    if value.is_int() && let Ok(index) = usize::try_from(value.as_int()) {
        return Ok(index);
    }
    let index = to_integer_or_infinity(rt, value)?;
    if index < 0.0 {
        return Err(range_error(rt, "byteOffset cannot be negative"));
    }
    if index > 9_007_199_254_740_991.0 {
        return Err(range_error(rt, "byteOffset larger than (2 ** 53) - 1"));
    }
    Ok(index as usize)
}

/// The address of the `width` bytes at `index` of the live view, or the `TypeError`
/// (detached) / `RangeError` (outside the view).
fn locate(rt: &mut Rt, view: &JsDataView, index: usize, width: usize) -> PyResult<*mut u8> {
    let Some((data, length)) = view.core.bounds(0) else {
        return Err(type_error(rt, "Underlying ArrayBuffer has been detached from the view or out-of-bounds"));
    };
    if index.checked_add(width).is_none_or(|end| end > length) {
        return Err(range_error(rt, "Out of bounds access"));
    }
    Ok(data.wrapping_add(index))
}

/// `get<Kind>(byteOffset, littleEndian = false)`.
fn view_get(rt: &mut Rt, this: Value, args: &[Value], kind: ElemKind) -> PyResult<Value> {
    let view = this_view(rt, &this)?;
    let index = access_index(rt, arg(args, 0))?;
    let little = js_truthy(arg(args, 1));
    let width = kind.width();
    let at = locate(rt, view, index, width)?;
    let mut raw = [0_u8; 8];
    let start = if little { 0 } else { 8 - width };
    // SAFETY: `locate` checked `width` bytes at `at` inside the live span; `raw` is local.
    unsafe { core::ptr::copy_nonoverlapping(at, raw.as_mut_ptr().add(start), width) };
    let bits = if little { u64::from_le_bytes(raw) } else { u64::from_be_bytes(raw) };
    element::decode(rt, kind, bits)
}

/// `set<Kind>(byteOffset, value, littleEndian = false)`: refuses an immutable buffer before
/// reading any argument, then converts the value before locating the bytes (the conversion
/// may run guest code).
fn view_set(rt: &mut Rt, this: Value, args: &[Value], kind: ElemKind, body: &str) -> PyResult<Value> {
    let view = this_view(rt, &this)?;
    if view.core.is_readonly() {
        let shown = method_name(body);
        return Err(type_error(rt, format_args!("Cannot perform DataView.prototype.{shown} on an immutable ArrayBuffer")));
    }
    let index = access_index(rt, arg(args, 0))?;
    let bits = element::encode(rt, kind, arg(args, 1))?;
    let little = js_truthy(arg(args, 2));
    let width = kind.width();
    let at = locate(rt, view, index, width)?;
    let raw = if little { bits.to_le_bytes() } else { bits.to_be_bytes() };
    let start = if little { 0 } else { 8 - width };
    // SAFETY: `locate` checked `width` writable bytes at `at` inside the live span.
    unsafe { core::ptr::copy_nonoverlapping(raw.as_ptr().add(start), at, width) };
    Ok(Value::UNDEFINED)
}

fn view_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = this_view(rt, &this)?;
    let text = match view.core.bounds(0) {
        Some((_, length)) => {
            let offset = view.core.byte_offset.get();
            format!("DataView {{ byteLength: {length}, byteOffset: {offset} }}")
        }
        None => "DataView { (detached) }".to_owned(),
    };
    crate::js_runtime::new_str(rt, &text)
}

/// The Python export: the view's bytes (`"B"`), pinned by a lease on the buffer's cell.
///
/// # Safety
/// Called only by the buffer protocol, as [`BufferProcs::get`].
unsafe fn export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let Some(view) = data_view(&this) else {
        return Err(type_error(rt, "a bytes-like object is required"));
    };
    let Some((data, length)) = view.core.bounds(0) else {
        return Err(type_error(rt, "Cannot export a DataView whose ArrayBuffer is detached"));
    };
    let access = if view.core.is_readonly() { BufferAccess::ReadOnly } else { BufferAccess::Writable };
    let lease = CellLease::acquire(view.core.cell.rc());
    // SAFETY: as for the `ArrayBuffer` export: the lease pins the cell's storage, which is
    // not freed or moved while an export is counted.
    Ok(unsafe { BufferExport::bytes(data, length, access, Some(lease)) })
}

static PROCS: BufferProcs = BufferProcs::new(export);
