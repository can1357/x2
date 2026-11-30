//! ctypes instances (`CDataObject`) and their classes: `_CData`, `Structure`, `Union`,
//! `Array`, `_SimpleCData` and `_Pointer` (`_ctypes.c`).
//!
//! An instance's memory is either its own zeroed `calloc` block, freed by its destructor, or
//! memory owned by its base object (`_b_base_`) or by foreign code. Objects that must outlive
//! the data stored in the memory are kept in `_objects` of the root object, keyed by the
//! path of indices from the root (CPython's `KeepRef`).

use core::cell::Cell;
use core::ptr::{self, NonNull};
use std::rc::Rc;

use abi::{GcHeader, Value, rooted};
use objects::buffer::{
    BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs, ExportCounter,
};
use objects::layout::object_of;
use objects::slice::{self, Slice};
use objects::typeops::{self, ForeignTypeSpec, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, bytes,
    call as pycall, container, descr, dict, int, native, number, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::fields::{self, Accessor};
use super::stginfo;
use super::{
    ARRAY, ARRAY_TYPE, CDATA, FUNCPTR_TYPE, POINTER, POINTER_TYPE, SIMPLE, SIMPLE_TYPE,
    STRUCT_TYPE, STRUCTURE, TYPEFLAG_HASPOINTER, TYPEFLAG_ISPOINTER, UNION, UNION_TYPE, registered,
};

/// The extra state of `CFuncPtr` instances (`PyCFuncPtrObject`); `UNBOUND` means NULL.
pub struct FuncFields {
    /// The callback thunk, for functions made from Python callables.
    pub thunk: Cell<Value>,
    /// The Python callable (a thunk's), or the function object itself.
    pub callable: Cell<Value>,
    /// `from_param` methods overriding the class's.
    pub converters: Cell<Value>,
    /// `argtypes` overriding the class's.
    pub argtypes: Cell<Value>,
    /// `restype` overriding the class's.
    pub restype: Cell<Value>,
    /// `restype._check_retval_` overriding the class's.
    pub checker: Cell<Value>,
    /// `errcheck`.
    pub errcheck: Cell<Value>,
    /// The parameter flags given at creation.
    pub paramflags: Cell<Value>,
}

/// A ctypes instance (`CDataObject`).
pub struct CData {
    owner: Cell<Option<NonNull<GcHeader>>>,
    /// The memory block (`b_ptr`).
    pub ptr: Cell<*mut u8>,
    /// Bytes in the block (`b_size`).
    pub size: Cell<isize>,
    /// Number of references kept (`b_length`).
    pub length: Cell<isize>,
    /// Index into the base object's keep-alive list (`b_index`).
    pub index: Cell<isize>,
    /// True when this object owns its memory (`b_needsfree`).
    pub needsfree: Cell<bool>,
    owned: Cell<*mut u8>,
    owned_size: Cell<usize>,
    /// The object whose memory this one is a view of (`b_base`), `UNBOUND` for none.
    pub base: Cell<Value>,
    /// Kept objects (`b_objects`): `UNBOUND` until first needed, then a dict or `None`.
    pub objects: Cell<Value>,
    exports: Rc<ExportCounter>,
    /// The `CFuncPtr` state.
    pub func: FuncFields,
}

impl CData {
    fn new() -> Self {
        let unbound = || Cell::new(Value::UNBOUND);
        Self {
            owner: Cell::new(None),
            ptr: Cell::new(ptr::null_mut()),
            size: Cell::new(0),
            length: Cell::new(0),
            index: Cell::new(0),
            needsfree: Cell::new(false),
            owned: Cell::new(ptr::null_mut()),
            owned_size: Cell::new(0),
            base: unbound(),
            objects: unbound(),
            exports: Rc::new(ExportCounter::new()),
            func: FuncFields {
                thunk: unbound(),
                callable: unbound(),
                converters: unbound(),
                argtypes: unbound(),
                restype: unbound(),
                checker: unbound(),
                errcheck: unbound(),
                paramflags: unbound(),
            },
        }
    }

    /// Stores `value` into one of this object's value cells, behind the write barrier.
    pub fn store(&self, rt: &Rt, cell: &Cell<Value>, value: Value) {
        if let Some(owner) = self.owner.get() {
            rt.barrier_object(owner);
        }
        cell.set(value);
    }
}

impl Drop for CData {
    fn drop(&mut self) {
        let owned = self.owned.get();
        if !owned.is_null() {
            // SAFETY: the block came from `calloc`/`realloc` and is freed exactly once.
            unsafe { libc::free(owned.cast()) };
        }
    }
}

// SAFETY: every Python reference is in a traced cell; destruction frees only the owned block.
unsafe impl native::NativeObject for CData {
    fn trace(&self, tracer: &mut gc::Tracer) {
        let func = &self.func;
        for cell in [
            &self.base,
            &self.objects,
            &func.thunk,
            &func.callable,
            &func.converters,
            &func.argtypes,
            &func.restype,
            &func.checker,
            &func.errcheck,
            &func.paramflags,
        ] {
            tracer.value(cell.get());
        }
    }

    fn external_bytes(&self) -> usize {
        self.owned_size.get()
    }
}

/// The ctypes instance behind `value` (`CDataObject_Check`).
pub fn get(value: &Value) -> Option<&CData> {
    native::get::<CData>(value)
}

/// Allocates an instance of `class` with no memory yet (`tp_alloc`).
fn alloc(rt: &mut Rt, class: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("a ctypes class");
    let object = native::alloc(rt, ty, CData::new())?;
    get(&object)
        .expect("fresh CData")
        .owner
        .set(object_of(object));
    Ok(object)
}

/// Gives `object` a fresh zeroed block of `size` bytes (`PyCData_MallocBuffer`): at least
/// 16 bytes, as CPython's inline buffer, so small objects can be resized within it.
fn malloc_buffer(rt: &mut Rt, object: Value, size: isize) -> PyResult<()> {
    let data = get(&object).expect("CData");
    let capacity = (size.max(0) as usize).max(16);
    let block = super::memory::calloc(rt, capacity)?;
    data.owned.set(block.as_ptr());
    data.owned_size.set(capacity);
    data.ptr.set(block.as_ptr());
    data.needsfree.set(true);
    data.size.set(size);
    native::sync_external::<CData>(rt, &object);
    Ok(())
}

/// A new instance of `class` owning zeroed memory (`generic_pycdata_new`).
pub fn generic_new(rt: &mut Rt, class: Value) -> PyResult<Value> {
    let Some(info) = stginfo::from_type(class) else {
        return Err(rt.raise(Exc::TypeError, "abstract class"));
    };
    info.dict_final.set(true);
    let object = alloc(rt, class)?;
    get(&object).expect("CData").length.set(info.length.get());
    malloc_buffer(rt, object, info.size.get())?;
    Ok(object)
}

/// An instance of `class` viewing `address` inside `base`, or a copy of the data at
/// `address` when `base` is `None` (`PyCData_FromBaseObj`).
pub fn from_base_obj(
    rt: &mut Rt,
    class: Value,
    base: Option<Value>,
    index: isize,
    address: *mut u8,
) -> PyResult<Value> {
    let Some(info) = stginfo::from_type(class) else {
        return Err(rt.raise(Exc::TypeError, "abstract class"));
    };
    info.dict_final.set(true);
    let object = alloc(rt, class)?;
    let data = get(&object).expect("CData");
    data.length.set(info.length.get());
    data.size.set(info.size.get());
    data.index.set(index);
    if let Some(base) = base {
        data.ptr.set(address);
        data.needsfree.set(false);
        data.store(rt, &data.base, base);
    } else {
        malloc_buffer(rt, object, info.size.get())?;
        // SAFETY: the source holds an instance of `class` (caller contract) and the fresh
        // block holds `size` bytes.
        unsafe {
            ptr::copy_nonoverlapping(address, data.ptr.get(), info.size.get().max(0) as usize);
        }
    }
    Ok(object)
}

/// An instance of `class` over foreign memory at `address` (`PyCData_AtAddress`).
pub fn at_address(rt: &mut Rt, class: Value, address: *mut u8) -> PyResult<Value> {
    let shown = super::from_pointer(rt, address)?;
    super::audit(rt, "ctypes.cdata", &[shown])?;
    let Some(info) = stginfo::from_type(class) else {
        return Err(rt.raise(Exc::TypeError, "abstract class"));
    };
    info.dict_final.set(true);
    let object = alloc(rt, class)?;
    let data = get(&object).expect("CData");
    data.ptr.set(address);
    data.length.set(info.length.get());
    data.size.set(info.size.get());
    Ok(object)
}

/// The root object whose `_objects` holds this object's references, with `_objects`
/// created (`PyCData_GetContainer`).
fn container_of(rt: &mut Rt, target: Value) -> PyResult<Value> {
    let mut current = target;
    loop {
        let base = get(&current).expect("CData").base.get();
        if base.is_unbound() || base.is_none() {
            break;
        }
        current = base;
    }
    let data = get(&current).expect("CData");
    if data.objects.get().is_unbound() {
        let objects = if data.length.get() != 0 {
            dict::new(rt)?
        } else {
            Value::NONE
        };
        data.store(rt, &data.objects, objects);
    }
    Ok(current)
}

/// The kept objects of `source`'s root (`GetKeepedObjects`).
pub fn kept_objects(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let container = container_of(rt, source)?;
    Ok(get(&container).expect("CData").objects.get())
}

/// `"%x"` of the index followed by `":%x"` of each base hop (`unique_key`).
fn unique_key(rt: &mut Rt, target: Value, index: isize) -> PyResult<Value> {
    let mut key = format!("{:x}", index as i32);
    let mut current = target;
    loop {
        let data = get(&current).expect("CData");
        let base = data.base.get();
        if base.is_unbound() || base.is_none() {
            break;
        }
        if key.len() > 255 - 2 * size_of::<isize>() {
            return Err(rt.raise(Exc::ValueError, "ctypes object structure too deep"));
        }
        key = format!("{key}:{:x}", data.index.get() as i32);
        current = base;
    }
    string::from_str(rt, &key)
}

/// Keeps `keep` alive as long as `target`'s memory (`KeepRef`).
pub fn keep_ref(rt: &mut Rt, target: Value, index: isize, keep: Value) -> PyResult<()> {
    if keep.is_none() || keep.is_unbound() {
        return Ok(());
    }
    let container = container_of(rt, target)?;
    let data = get(&container).expect("CData");
    let objects = data.objects.get();
    let Some(objects) = Gc::<dict::Dict>::exact(objects) else {
        data.store(rt, &data.objects, keep);
        return Ok(());
    };
    rooted(rt, 1, |rt, values| {
        values.set(0, unique_key(rt, target, index)?);
        dict::setitem(rt, objects, values[0], keep)
    })
}

/// Reads a value of type `class` at `address` inside `source` (`PyCData_get`): a simple
/// value converts to Python, anything else is an instance viewing the memory.
pub fn get_value(
    rt: &mut Rt,
    class: Value,
    accessor: Option<Accessor>,
    source: Value,
    index: isize,
    size: isize,
    address: *mut u8,
) -> PyResult<Value> {
    if let Some(accessor) = accessor {
        // SAFETY: `address` is inside `source`'s live memory, sized for the field.
        return unsafe { fields::get(rt, accessor, address, size) };
    }
    if let Some(info) = stginfo::from_type(class)
        && let Some(accessor) = info.accessor.get()
        && !stginfo::simple_instance(rt, class)
    {
        // SAFETY: as above.
        return unsafe { fields::get(rt, accessor, address, size) };
    }
    from_base_obj(rt, class, Some(source), index, address)
}

/// Stores `value` as type `class` at `address` and returns what must be kept alive
/// (`_PyCData_set`).
fn set_inner(
    rt: &mut Rt,
    class: Value,
    accessor: Option<Accessor>,
    value: Value,
    size: isize,
    address: *mut u8,
) -> PyResult<Value> {
    if let Some(accessor) = accessor {
        // SAFETY: `address` is inside the destination's live memory, sized for the field.
        return unsafe { fields::set(rt, accessor, address, value, size) };
    }
    let class_name =
        Gc::<Type>::downcast(class).map_or_else(String::new, |ty| ty.display_name().to_string());
    let Some(source) = get(&value) else {
        if let Some(info) = stginfo::from_type(class)
            && let Some(accessor) = info.accessor.get()
        {
            // SAFETY: as above.
            return unsafe { fields::set(rt, accessor, address, value, size) };
        }
        if let Some(arguments) = Gc::<tuple::Tuple>::downcast(value) {
            let items: Vec<Value> = tuple::as_slice(&arguments).to_vec();
            let Ok(object) = pycall::call(rt, class, &items, Value::NONE) else {
                let runtime_error = rt.ty(BuiltinType::RuntimeError);
                return Err(super::extend_error(
                    rt,
                    runtime_error,
                    &format!("({class_name}) "),
                ));
            };
            return set_inner(rt, class, accessor, object, size, address);
        }
        if value.is_none() && super::type_instance_of(rt, class, &POINTER_TYPE) {
            // SAFETY: as above.
            unsafe { fields::write_pointer(address, ptr::null_mut()) };
            return Ok(Value::NONE);
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected {class_name} instance, got {}",
                rt.type_name(value)
            ),
        ));
    };
    if typeops::isinstance(rt, value, class)? {
        // SAFETY: both are instances of `class`; `size` bytes are valid in each.
        unsafe { ptr::copy(source.ptr.get(), address, size.max(0) as usize) };
        return kept_objects(rt, value);
    }
    if super::type_instance_of(rt, class, &POINTER_TYPE) && super::instance_of(rt, value, &ARRAY) {
        let array_info = stginfo::from_object(rt, value).expect("array info");
        let pointer_info = stginfo::from_type(class).expect("pointer info");
        if array_info.proto.get() != pointer_info.proto.get() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "incompatible types, {} instance instead of {class_name} instance",
                    rt.type_name(value)
                ),
            ));
        }
        // SAFETY: a pointer-sized destination.
        unsafe { fields::write_pointer(address, source.ptr.get()) };
        let keep = kept_objects(rt, value)?;
        return tuple::from_slice(rt, &[keep, value]);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "incompatible types, {} instance instead of {class_name} instance",
            rt.type_name(value)
        ),
    ))
}

/// Stores `value` as type `class` at `address` inside `target` (`PyCData_set`).
#[expect(clippy::too_many_arguments, reason = "mirrors CPython's PyCData_set")]
pub fn set_value(
    rt: &mut Rt,
    target: Value,
    class: Value,
    accessor: Option<Accessor>,
    value: Value,
    index: isize,
    size: isize,
    address: *mut u8,
) -> PyResult<()> {
    if get(&target).is_none() {
        return Err(rt.raise(Exc::TypeError, "not a ctype instance"));
    }
    let keep = set_inner(rt, class, accessor, value, size, address)?;
    keep_ref(rt, target, index, keep)
}

/// `_ctypes.resize(obj, size)`; `from_frame` certifies a direct call from a bytecode call
/// window ([`objects::buffer::ExportCounter::held_from_frame`]).
///
/// # Safety
/// When `from_frame` is true, the caller holds no heap value but `object` and its rooted
/// arguments.
pub unsafe fn resize(rt: &mut Rt, object: Value, size: isize, from_frame: bool) -> PyResult<()> {
    let Some(info) = stginfo::from_object(rt, object) else {
        return Err(rt.raise(Exc::TypeError, "expected ctypes instance"));
    };
    let data = get(&object).expect("CData");
    if size < info.size.get() {
        return Err(rt.raise(
            Exc::ValueError,
            format!("minimum size is {}", info.size.get()),
        ));
    }
    if !data.needsfree.get() {
        return Err(rt.raise(
            Exc::ValueError,
            "Memory cannot be resized because this object doesn't own it",
        ));
    }
    // Unreachable views are collected first (ADR 0120).
    // SAFETY: the type's layout information is reachable from the rooted `object`; the
    // certificate is the caller's.
    if unsafe { data.exports.held_from_frame(rt, from_frame) } != 0 {
        return Err(rt.raise(
            Exc::BufferError,
            "Existing exports of data: object cannot be re-sized",
        ));
    }
    let wanted = size as usize;
    let capacity = data.owned_size.get();
    if wanted > capacity {
        // SAFETY: `owned` came from `calloc`/`realloc`; on failure it stays valid.
        let grown = unsafe { libc::realloc(data.owned.get().cast(), wanted) }.cast::<u8>();
        if grown.is_null() {
            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
        }
        // SAFETY: the new tail is part of the grown block.
        unsafe { ptr::write_bytes(grown.add(capacity), 0, wanted - capacity) };
        data.owned.set(grown);
        data.owned_size.set(wanted);
        data.ptr.set(grown);
    }
    data.size.set(size);
    native::sync_external::<CData>(rt, &object);
    Ok(())
}

/// `ctypes.cast(obj, typ)` behind `_cast_addr` (`cast_lock_held`).
pub fn cast(rt: &mut Rt, address: *mut u8, source: Value, ctype: Value) -> PyResult<Value> {
    check_pointer_type(rt, ctype)?;
    let result = pycall::call(rt, ctype, &[], Value::NONE)?;
    rooted(rt, 2, |rt, values| {
        values.set(0, result);
        let Some(target) = get(&result) else {
            return Err(rt.raise(Exc::TypeError, "cast() argument 2 must be a pointer type"));
        };
        if let Some(data) = get(&source) {
            container_of(rt, source)?;
            if data.objects.get().is_none() {
                values.set(1, dict::new(rt)?);
                data.store(rt, &data.objects, values[1]);
            }
            let objects = data.objects.get();
            target.store(rt, &target.objects, objects);
            if let Some(objects) = Gc::<dict::Dict>::exact(objects) {
                let key = fields::from_u64(rt, source.addr() as u64)?;
                dict::setitem(rt, objects, key, source)?;
            }
        }
        // SAFETY: pointer-like types hold a pointer at the start of their memory.
        unsafe { fields::write_pointer(target.ptr.get(), address) };
        Ok(result)
    })
}

/// `cast_check_pointertype`.
fn check_pointer_type(rt: &mut Rt, ctype: Value) -> PyResult<()> {
    if super::type_instance_of(rt, ctype, &POINTER_TYPE)
        || super::type_instance_of(rt, ctype, &FUNCPTR_TYPE)
    {
        return Ok(());
    }
    if let Some(info) = stginfo::from_type(ctype) {
        let proto = info.proto.get();
        if Gc::<string::Str>::downcast(proto).is_some()
            && super::text(proto)
                .chars()
                .next()
                .is_some_and(|code| "sPzUZXO".contains(code))
        {
            return Ok(());
        }
    }
    let shown = if Gc::<Type>::downcast(ctype).is_some() {
        Gc::<Type>::downcast(ctype)
            .expect("type")
            .display_name()
            .to_string()
    } else {
        rt.type_name(ctype).to_string()
    };
    Err(rt.raise(
        Exc::TypeError,
        format!("cast() argument 2 must be a pointer type, not {shown}"),
    ))
}

// ---------------------------------------------------------------------------------------
// Buffer protocol

struct CDataLease {
    _counter: Rc<dyn BufferLease>,
}
// SAFETY: holds only the Rust export counter.
unsafe impl BufferLease for CDataLease {}

/// The innermost item type of an array type (`PyCData_item_type`).
fn item_type(rt: &mut Rt, class: Value) -> Value {
    if super::type_instance_of(rt, class, &ARRAY_TYPE)
        && let Some(info) = stginfo::from_type(class)
    {
        return item_type(rt, info.proto.get());
    }
    class
}

/// The buffer export of a ctypes instance (`PyCData_NewGetBuffer`): writable memory with
/// the class's PEP 3118 format and shape.
unsafe fn export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let data = get(&this).expect("ctypes instances are CData");
    let info = stginfo::from_object(rt, this);
    let class = rt.type_of(this).value(rt);
    let item = item_type(rt, class);
    let itemsize = stginfo::from_type(item).map_or(0, |info| info.size.get().max(0) as usize);
    let lease: Rc<dyn BufferLease> = Rc::new(CDataLease {
        _counter: ExportCounter::acquire(&data.exports),
    });
    let pointer = data.ptr.get();
    let Some(info) = info else {
        let length = data.size.get().max(0) as usize;
        // SAFETY: the object's memory spans `size` bytes and cannot be resized while the
        // lease counts this export.
        return Ok(unsafe {
            BufferExport::bytes(pointer, length, BufferAccess::Writable, Some(lease))
        });
    };
    let format = info
        .format
        .borrow()
        .clone()
        .unwrap_or_else(|| "B".to_owned());
    let shape: Vec<usize> = info.shape.borrow().as_ref().map_or_else(Vec::new, |shape| {
        shape.iter().map(|&dim| dim.max(0) as usize).collect()
    });
    let mut strides = vec![0_isize; shape.len()];
    let mut step = itemsize as isize;
    for (stride, &dim) in strides.iter_mut().zip(&shape).rev() {
        *stride = step;
        step *= dim as isize;
    }
    // `view->len = self->b_size`: after `resize()` the block is larger than the class's
    // shape describes, and the export spans all of it (a cast to "B" sees every byte).
    let nbytes = data.size.get().max(0) as usize;
    // SAFETY: the memory holds `nbytes` bytes (at least the elements the shape addresses,
    // laid out C-contiguously) and cannot be resized while the lease counts this export.
    Ok(unsafe {
        BufferExport::new(
            pointer,
            nbytes,
            &format,
            itemsize,
            shape,
            strides,
            BufferAccess::Writable,
            Some(lease),
        )
    })
}

static BUFFER_PROCS: BufferProcs = BufferProcs::new(export);

// ---------------------------------------------------------------------------------------
// _CData

const fn cdata_from_outparam(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn cdata_hash(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "unhashable type"))
}

fn cdata_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let info = stginfo::from_object(rt, this).expect("ctypes instances have storage info");
    if info.flags.get() & (TYPEFLAG_ISPOINTER | TYPEFLAG_HASPOINTER) != 0 {
        return Err(rt.raise(
            Exc::ValueError,
            "ctypes objects containing pointers cannot be pickled",
        ));
    }
    let data = get(&this).expect("CData");
    rooted(rt, 3, |rt, values| {
        values.set(0, super::getattr(rt, this, "__dict__")?);
        let (pointer, length) = (data.ptr.get(), data.size.get().max(0) as usize);
        // SAFETY: the object's memory spans `size` bytes.
        let memory = unsafe { core::slice::from_raw_parts(pointer, length) };
        values.set(1, bytes::from_bytes(rt, memory)?);
        values.set(2, tuple::from_slice(rt, &[values[0], values[1]])?);
        let class = rt.type_of(this).value(rt);
        values.set(2, tuple::from_slice(rt, &[class, values[2]])?);
        let unpickle = super::unpickle_function(rt);
        tuple::from_slice(rt, &[unpickle, values[2]])
    })
}

fn cdata_setstate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (state, data_value) = (args[0], args[1]);
    if !rt.has_type_flags(state, TypeFlags::DICT_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "__setstate__() argument 1 must be dict, not {}",
                rt.arg_type_name(state)
            ),
        ));
    }
    let payload = if let Some(text) = Gc::<string::Str>::downcast(data_value) {
        text.to_string().into_bytes()
    } else {
        objects::buffer::to_vec(rt, data_value)?
    };
    let data = get(&this).expect("CData");
    let count = payload.len().min(data.size.get().max(0) as usize);
    // SAFETY: the object's memory spans at least `count` bytes.
    unsafe { ptr::copy(payload.as_ptr(), data.ptr.get(), count) };
    let own = super::getattr(rt, this, "__dict__")?;
    let Some(own) = Gc::<dict::Dict>::downcast(own) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}.__dict__ must be a dictionary, not {}",
                rt.type_name(this),
                rt.type_name(own)
            ),
        ));
    };
    dict::update_mapping(rt, own, state)?;
    Ok(Value::NONE)
}

fn b_base(_: &mut Rt, this: Value) -> PyResult<Value> {
    let base = get(&this).expect("CData").base.get();
    Ok(if base.is_unbound() { Value::NONE } else { base })
}

fn b_needsfree(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(get(&this).expect("CData").needsfree.get())).expect("small"))
}

fn b_objects(_: &mut Rt, this: Value) -> PyResult<Value> {
    let objects = get(&this).expect("CData").objects.get();
    Ok(if objects.is_unbound() {
        Value::NONE
    } else {
        objects
    })
}

static CDATA_METHODS: &[MethodDef] = &[
    MethodDef::method("__ctypes_from_outparam__", NativeFn::NoArgs(cdata_from_outparam)).with_doc(
        "__ctypes_from_outparam__($self, /)\n--\n\ndefault __ctypes_from_outparam__ method returns self.",
    ),
    MethodDef::method("__setstate__", NativeFn::Positional { min: 2, max: 2, f: cdata_setstate })
        .with_doc("__setstate__($self, dict, data, /)\n--\n\n"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(cdata_reduce))
        .with_doc("__reduce__($self, /)\n--\n\n"),
    MethodDef::method("__hash__", NativeFn::NoArgs(cdata_hash)).with_doc("Return hash(self)."),
    MethodDef::getter("_b_base_", b_base).as_member().with_doc("the base object"),
    MethodDef::getter("_b_needsfree_", b_needsfree)
        .as_member()
        .with_doc("whether the object owns the memory or not"),
    MethodDef::getter("_objects", b_objects)
        .as_member()
        .with_doc("internal objects tree (NEVER CHANGE THIS OBJECT!)"),
];

/// `tp_new` of the instantiable ctypes classes (`GenericPyCData_new`).
fn generic_new_method(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    generic_new(rt, class)
}

// ---------------------------------------------------------------------------------------
// Structure / Union

/// Assigns positional initializers to the fields of `class` and its ctypes bases
/// (`_init_pos_args`); returns the index of the next argument.
fn init_pos_args(
    rt: &mut Rt,
    this: Value,
    class: Gc<Type>,
    args: &[Value],
    keywords: Option<Gc<tuple::Tuple>>,
    mut index: isize,
) -> PyResult<isize> {
    if let Some(base) = class.base.get()
        && stginfo::from_type(base.value(rt)).is_some()
    {
        index = init_pos_args(rt, this, base, args, keywords, index)?;
    }
    let info = stginfo::from_type(class.value(rt)).expect("concrete structure");
    let namespace = Gc::<dict::Dict>::downcast(class.dict.get()).expect("namespace");
    let key = super::name(rt, "_fields_")?;
    let Some(fields) = dict::lookup(rt, namespace, key)? else {
        return Ok(index);
    };
    let mut position = index;
    while position < info.length.get() && (position as usize) < args.len() {
        let offset = int::from_i64(rt, (position - index) as i64)?;
        let pair = container::getitem(rt, fields, offset)?;
        let field_name = container::getitem(rt, pair, Value::int(0).expect("small"))?;
        let value = args[position as usize];
        if let Some(keywords) = keywords {
            for keyword in tuple::as_slice(&keywords).to_vec() {
                if objects::compare::eq(rt, keyword, field_name)? {
                    let shown = super::repr_text(rt, field_name)?;
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!("duplicate values for field {shown}"),
                    ));
                }
            }
        }
        objects::attribute::setattr(rt, this, field_name, value)?;
        position += 1;
    }
    Ok(info.length.get())
}

fn struct_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    if positional > 0 {
        let class = rt.type_of(this);
        let next = init_pos_args(rt, this, class, &args[..positional], keywords, 0)?;
        if next < positional as isize {
            return Err(rt.raise(Exc::TypeError, "too many initializers"));
        }
    }
    if let Some(keywords) = keywords {
        for index in 0..count {
            let key = tuple::item(keywords, index);
            objects::attribute::setattr(rt, this, key, args[positional + index])?;
        }
    }
    Ok(Value::NONE)
}

static STRUCT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(generic_new_method))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(struct_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
];

// ---------------------------------------------------------------------------------------
// Array

fn no_keywords(rt: &mut Rt, kwnames: Value, name: &str) -> PyResult<()> {
    if Gc::<tuple::Tuple>::downcast(kwnames).is_some_and(|names| tuple::len(names) != 0) {
        return Err(rt.raise(Exc::TypeError, format!("{name} takes no keyword arguments")));
    }
    Ok(())
}

fn array_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    for (index, &value) in args[..positional].iter().enumerate() {
        let key = int::from_i64(rt, index as i64)?;
        container::setitem(rt, this, key, value)?;
    }
    Ok(Value::NONE)
}

fn array_item(rt: &mut Rt, this: Value, index: isize) -> PyResult<Value> {
    let data = get(&this).expect("CData");
    if index < 0 || index >= data.length.get() {
        return Err(rt.raise(Exc::IndexError, "invalid index"));
    }
    let info = stginfo::from_object(rt, this).expect("array info");
    let size = info.size.get() / info.length.get();
    let address = data.ptr.get().wrapping_offset(index * size);
    get_value(
        rt,
        info.proto.get(),
        info.accessor.get(),
        this,
        index,
        size,
        address,
    )
}

fn has_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.type_of(value).slot(Slot::Index).is_some()
}

fn array_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let data = get(&this).expect("CData");
    if has_index(rt, key) {
        let mut index = number::index_isize(rt, key, Some(Exc::IndexError))?;
        if index < 0 {
            index += data.length.get();
        }
        return array_item(rt, this, index);
    }
    let Some(range) = Gc::<Slice>::downcast(key) else {
        return Err(rt.raise(Exc::TypeError, "indices must be integers"));
    };
    let (start, _, step, count) = slice::resolve(rt, range, data.length.get().max(0) as usize)?;
    let info = stginfo::from_object(rt, this).expect("array info");
    let item_info = stginfo::from_type(info.proto.get()).expect("item info");
    let item_accessor = item_info.accessor.get();
    let base = data.ptr.get();
    if item_accessor.is_some_and(|accessor| accessor.is_native("c")) {
        let mut selected = Vec::with_capacity(count);
        for position in 0..count {
            let address = base.wrapping_offset(start + position as isize * step);
            // SAFETY: every selected index is inside the array.
            selected.push(unsafe { *address });
        }
        return bytes::from_bytes(rt, &selected);
    }
    if item_accessor.is_some_and(|accessor| accessor.is_native("u")) {
        let mut units = Vec::with_capacity(count);
        for position in 0..count {
            let address = base.wrapping_offset((start + position as isize * step) * 4);
            // SAFETY: every selected index is inside the array.
            units.push(unsafe { fields::read_wide(address, 1) }[0]);
        }
        return fields::wide_to_str(rt, &units);
    }
    let list = objects::list::from_slice(rt, &[])?;
    let items = Gc::<objects::list::List>::downcast(list).expect("list");
    rooted(rt, 1, |rt, values| {
        values.set(0, list);
        for position in 0..count {
            let item = array_item(rt, this, start + position as isize * step)?;
            objects::list::append(rt, items, item)?;
        }
        Ok(list)
    })
}

fn array_set_item(rt: &mut Rt, this: Value, index: isize, value: Value) -> PyResult<()> {
    let info = stginfo::from_object(rt, this).expect("array info");
    if index < 0 || index >= info.length.get() {
        return Err(rt.raise(Exc::IndexError, "invalid index"));
    }
    let data = get(&this).expect("CData");
    let size = info.size.get() / info.length.get();
    let address = data.ptr.get().wrapping_offset(index * size);
    set_value(
        rt,
        this,
        info.proto.get(),
        info.accessor.get(),
        value,
        index,
        size,
        address,
    )
}

fn array_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (key, value) = (args[0], args[1]);
    let data = get(&this).expect("CData");
    if has_index(rt, key) {
        let mut index = number::index_isize(rt, key, Some(Exc::IndexError))?;
        if index < 0 {
            index += data.length.get();
        }
        array_set_item(rt, this, index, value)?;
        return Ok(Value::NONE);
    }
    let Some(range) = Gc::<Slice>::downcast(key) else {
        return Err(rt.raise(Exc::TypeError, "indices must be integer"));
    };
    let (start, _, step, count) = slice::resolve(rt, range, data.length.get().max(0) as usize)?;
    let other = container::len(rt, value)?;
    if other != count {
        return Err(rt.raise(Exc::ValueError, "Can only assign sequence of same size"));
    }
    for position in 0..count {
        let key = int::from_i64(rt, position as i64)?;
        let item = container::getitem(rt, value, key)?;
        array_set_item(rt, this, start + position as isize * step, item)?;
    }
    Ok(Value::NONE)
}

fn array_delitem(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "Array does not support item deletion"))
}

fn array_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, get(&this).expect("CData").length.get() as i64)
}

fn array_class_getitem(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

const ARRAY_DOC: &str = "Abstract base class for arrays.\n\nThe recommended way to create concrete array types is by multiplying any\nctypes data type with a non-negative integer. Alternatively, you can subclass\nthis type and define _length_ and _type_ class variables. Array elements can\nbe read and written using standard subscript and slice accesses for slice\nreads, the resulting object is not itself an Array.";

static ARRAY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(generic_new_method))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(array_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("__len__", NativeFn::NoArgs(array_len)).with_doc("Return len(self)."),
    MethodDef::method("__getitem__", NativeFn::OneArg(array_getitem)).with_doc("Return self[key]."),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: array_setitem,
        },
    )
    .with_doc("Set self[key] to value."),
    MethodDef::method("__delitem__", NativeFn::OneArg(array_delitem)).with_doc("Delete self[key]."),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(array_class_getitem))
        .with_doc("Arrays are generic over the type of their elements"),
];

fn memory_of(this: Value) -> (*mut u8, usize) {
    let data = get(&this).expect("CData");
    (data.ptr.get(), data.size.get().max(0) as usize)
}

fn char_array_raw_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (pointer, size) = memory_of(this);
    // SAFETY: the array's memory spans `size` bytes.
    bytes::from_bytes(rt, unsafe { core::slice::from_raw_parts(pointer, size) })
}

fn char_array_raw_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "attribute 'raw' of '{}' objects cannot be deleted",
                rt.type_name(this)
            ),
        ));
    };
    let data = objects::buffer::to_vec(rt, value)?;
    let (pointer, size) = memory_of(this);
    if data.len() > size {
        return Err(rt.raise(Exc::ValueError, "byte string too long"));
    }
    // SAFETY: `data.len() <= size` bytes fit the array.
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len()) };
    Ok(())
}

fn char_array_value_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (pointer, size) = memory_of(this);
    // SAFETY: the array's memory spans `size` bytes.
    let memory = unsafe { core::slice::from_raw_parts(pointer, size) };
    let end = memory.iter().position(|&byte| byte == 0).unwrap_or(size);
    bytes::from_bytes(rt, &memory[..end])
}

fn char_array_value_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete attribute"));
    };
    let Some(data) = Gc::<bytes::Bytes>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("bytes expected instead of {} instance", rt.type_name(value)),
        ));
    };
    let data = bytes::as_bytes(&data);
    let (pointer, size) = memory_of(this);
    if data.len() > size {
        return Err(rt.raise(Exc::ValueError, "byte string too long"));
    }
    // SAFETY: `data.len() <= size` bytes fit the array.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len());
        if data.len() < size {
            *pointer.add(data.len()) = 0;
        }
    }
    Ok(())
}

fn wchar_array_value_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (pointer, size) = memory_of(this);
    let count = size / 4;
    // SAFETY: the array's memory spans `count` units.
    let units = unsafe { fields::read_wide(pointer, count) };
    let end = units.iter().position(|&unit| unit == 0).unwrap_or(count);
    fields::wide_to_str(rt, &units[..end])
}

fn wchar_array_value_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete attribute"));
    };
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "unicode string expected instead of {} instance",
                rt.type_name(value)
            ),
        ));
    };
    let (pointer, size) = memory_of(this);
    let capacity = size / 4;
    let mut units = fields::str_units(text);
    if units.len() > capacity {
        return Err(rt.raise(Exc::ValueError, "string too long"));
    }
    if units.len() < capacity {
        units.push(0);
    }
    // SAFETY: at most `capacity` units are written.
    unsafe { fields::write_wide(pointer, &units) };
    Ok(())
}

/// The `raw` and `value` attributes of `c_char` arrays.
pub static CHAR_ARRAY_GETSETS: &[MethodDef] = &[
    MethodDef::getset("raw", char_array_raw_get, char_array_raw_set),
    MethodDef::getset("value", char_array_value_get, char_array_value_set),
];

/// The `value` attribute of `c_wchar` arrays.
pub static WCHAR_ARRAY_GETSETS: &[MethodDef] =
    &[
        MethodDef::getset("value", wchar_array_value_get, wchar_array_value_set)
            .with_doc("string value"),
    ];

// ---------------------------------------------------------------------------------------
// _SimpleCData

fn simple_value_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let info = stginfo::from_object(rt, this).expect("simple info");
    let accessor = info.accessor.get().expect("simple accessor");
    let data = get(&this).expect("CData");
    // SAFETY: the object's memory holds one value of its type.
    unsafe { fields::get(rt, accessor, data.ptr.get(), info.size.get()) }
}

fn simple_value_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete attribute"));
    };
    let info = stginfo::from_object(rt, this).expect("simple info");
    let accessor = info.accessor.get().expect("simple accessor");
    let data = get(&this).expect("CData");
    // SAFETY: the object's memory holds one value of its type.
    let keep = unsafe { fields::set(rt, accessor, data.ptr.get(), value, info.size.get()) }?;
    keep_ref(rt, this, 0, keep)
}

fn simple_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("__init__ expected at most 1 argument, got {positional}"),
        ));
    }
    if positional == 1 {
        simple_value_set(rt, this, Some(args[0]))?;
    }
    Ok(Value::NONE)
}

fn simple_from_outparam(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    if stginfo::simple_instance(rt, class) {
        return Ok(this);
    }
    simple_value_get(rt, this)
}

fn simple_bool(_: &mut Rt, this: Value) -> PyResult<Value> {
    let (pointer, size) = memory_of(this);
    // SAFETY: the object's memory spans `size` bytes.
    let memory = unsafe { core::slice::from_raw_parts(pointer, size) };
    Ok(Value::from_bool(memory.iter().any(|&byte| byte != 0)))
}

fn simple_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.type_of(this);
    let simple = registered(rt, &SIMPLE);
    if ty.base.get() != Some(simple) {
        return string::from_str(
            rt,
            &format!("<{} object at {:#x}>", ty.display_name(), this.addr()),
        );
    }
    let value = simple_value_get(rt, this)?;
    let shown = super::repr_text(rt, value)?;
    string::from_str(rt, &format!("{}({shown})", ty.display_name()))
}

const SIMPLE_DOC: &str = "This non-public class is the base class of all fundamental ctypes data types.\nIt contains the common attributes of the fundamental ctypes data types.\n_SimpleCData is a subclass of _CData, so it inherits their methods and attributes.";

static SIMPLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(generic_new_method))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(simple_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::getset("value", simple_value_get, simple_value_set),
    MethodDef::method(
        "__ctypes_from_outparam__",
        NativeFn::NoArgs(simple_from_outparam),
    )
    .with_doc("__ctypes_from_outparam__($self, /)\n--\n\n"),
    MethodDef::method("__bool__", NativeFn::NoArgs(simple_bool))
        .with_doc("True if self else False"),
    MethodDef::method("__repr__", NativeFn::NoArgs(simple_repr)).with_doc("Return repr(self)."),
];

// ---------------------------------------------------------------------------------------
// _Pointer

fn deref(rt: &mut Rt, this: Value) -> PyResult<*mut u8> {
    let data = get(&this).expect("CData");
    // SAFETY: a pointer object's memory holds a pointer.
    let target = unsafe { fields::read_pointer(data.ptr.get()) };
    if target.is_null() {
        return Err(rt.raise(Exc::ValueError, "NULL pointer access"));
    }
    Ok(target)
}

fn pointer_item(rt: &mut Rt, this: Value, index: isize) -> PyResult<Value> {
    let target = deref(rt, this)?;
    let info = stginfo::from_object(rt, this).expect("pointer info");
    let proto = info.proto.get();
    let item_info = stginfo::from_type(proto).expect("pointed-to type info");
    let size = item_info.size.get();
    get_value(
        rt,
        proto,
        info.accessor.get(),
        this,
        index,
        size,
        target.wrapping_offset(index * size),
    )
}

fn pointer_set_item(rt: &mut Rt, this: Value, index: isize, value: Value) -> PyResult<()> {
    let target = deref(rt, this)?;
    let info = stginfo::from_object(rt, this).expect("pointer info");
    let proto = info.proto.get();
    let item_info = stginfo::from_type(proto).expect("pointed-to type info");
    let size = item_info.size.get();
    set_value(
        rt,
        this,
        proto,
        info.accessor.get(),
        value,
        index,
        size,
        target.wrapping_offset(index * size),
    )
}

fn contents_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = deref(rt, this)?;
    let info = stginfo::from_object(rt, this).expect("pointer info");
    from_base_obj(rt, info.proto.get(), Some(this), 0, target)
}

fn contents_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "Pointer does not support item deletion"));
    };
    let info = stginfo::from_object(rt, this).expect("pointer info");
    let Some(source) = get(&value) else {
        let proto = info.proto.get();
        let shown = Gc::<Type>::downcast(proto)
            .map_or_else(String::new, |ty| ty.display_name().to_string());
        return Err(rt.raise(
            Exc::TypeError,
            format!("expected {shown} instead of {}", rt.type_name(value)),
        ));
    };
    let data = get(&this).expect("CData");
    // SAFETY: a pointer object's memory holds a pointer.
    unsafe { fields::write_pointer(data.ptr.get(), source.ptr.get()) };
    keep_ref(rt, this, 1, value)?;
    let keep = kept_objects(rt, value)?;
    keep_ref(rt, this, 0, keep)
}

fn pointer_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    no_keywords(rt, kwnames, "POINTER")?;
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("POINTER expected at most 1 argument, got {}", args.len()),
        ));
    }
    if let Some(&value) = args.first() {
        contents_set(rt, this, Some(value))?;
    }
    Ok(Value::NONE)
}

fn pointer_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ready = stginfo::from_type(class).is_some_and(|info| !info.proto.get().is_unbound());
    if !ready {
        return Err(rt.raise(Exc::TypeError, "Cannot create instance: has no _type_"));
    }
    generic_new(rt, class)
}

fn pointer_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    if has_index(rt, key) {
        let index = number::index_isize(rt, key, Some(Exc::IndexError))?;
        return pointer_item(rt, this, index);
    }
    let Some(range) = Gc::<Slice>::downcast(key) else {
        return Err(rt.raise(Exc::TypeError, "Pointer indices must be integer"));
    };
    let (start_part, stop_part, step_part) = slice::parts(range);
    let step = if step_part.is_none() {
        1
    } else {
        let step = number::index_isize(rt, step_part, Some(Exc::ValueError))?;
        if step == 0 {
            return Err(rt.raise(Exc::ValueError, "slice step cannot be zero"));
        }
        step
    };
    let start = if start_part.is_none() {
        if step < 0 {
            return Err(rt.raise(Exc::ValueError, "slice start is required for step < 0"));
        }
        0
    } else {
        number::index_isize(rt, start_part, Some(Exc::ValueError))?
    };
    if stop_part.is_none() {
        return Err(rt.raise(Exc::ValueError, "slice stop is required"));
    }
    let stop = number::index_isize(rt, stop_part, Some(Exc::ValueError))?;
    let count = if (step > 0 && start > stop) || (step < 0 && start < stop) {
        0
    } else if step > 0 {
        (stop - start - 1) / step + 1
    } else {
        (stop - start + 1) / step + 1
    };
    let info = stginfo::from_object(rt, this).expect("pointer info");
    let item_info = stginfo::from_type(info.proto.get()).expect("pointed-to type info");
    let item_accessor = item_info.accessor.get();
    if item_accessor.is_some_and(|accessor| accessor.is_native("c")) {
        if count <= 0 {
            return bytes::from_bytes(rt, &[]);
        }
        let base = deref(rt, this)?;
        let mut selected = Vec::with_capacity(count as usize);
        for position in 0..count {
            let address = base.wrapping_offset(start + position * step);
            // SAFETY: the caller asked for these bytes of the pointed-to memory (as in C).
            selected.push(unsafe { *address });
        }
        return bytes::from_bytes(rt, &selected);
    }
    if item_accessor.is_some_and(|accessor| accessor.is_native("u")) {
        if count <= 0 {
            return string::from_str(rt, "");
        }
        let base = deref(rt, this)?;
        let mut units = Vec::with_capacity(count as usize);
        for position in 0..count {
            let address = base.wrapping_offset((start + position * step) * 4);
            // SAFETY: the caller asked for these units of the pointed-to memory (as in C).
            units.push(unsafe { fields::read_wide(address, 1) }[0]);
        }
        return fields::wide_to_str(rt, &units);
    }
    let list = objects::list::from_slice(rt, &[])?;
    let items = Gc::<objects::list::List>::downcast(list).expect("list");
    rooted(rt, 1, |rt, values| {
        values.set(0, list);
        for position in 0..count.max(0) {
            let item = pointer_item(rt, this, start + position * step)?;
            objects::list::append(rt, items, item)?;
        }
        Ok(list)
    })
}

fn pointer_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let key = args[0];
    if !has_index(rt, key) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "sequence index must be integer, not '{}'",
                rt.type_name(key)
            ),
        ));
    }
    let index = number::index_isize(rt, key, Some(Exc::IndexError))?;
    pointer_set_item(rt, this, index, args[1])?;
    Ok(Value::NONE)
}

fn pointer_delitem(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "Pointer does not support item deletion"))
}

fn pointer_bool(_: &mut Rt, this: Value) -> PyResult<Value> {
    let data = get(&this).expect("CData");
    // SAFETY: a pointer object's memory holds a pointer.
    let target = unsafe { fields::read_pointer(data.ptr.get()) };
    Ok(Value::from_bool(!target.is_null()))
}

const POINTER_DOC: &str = "Private, abstract base class for pointers.\n\nConcrete pointer types are created by calling POINTER() with the type that will be pointed to; this is done automatically by pointer().\n\nIf a pointer points to an array, its elements can be read and written using standard subscript and slice accesses. Pointer objects have no size, so len() will raise TypeError. Negative subscripts will read from the memory before the pointer (as in C), and out-of-range subscripts will probably crash with an access violation (if you\u{2019}re lucky).";

static POINTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(pointer_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(pointer_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::getset("contents", contents_get, contents_set)
        .with_doc("the object this pointer points to (read-write)"),
    MethodDef::method("__getitem__", NativeFn::OneArg(pointer_getitem))
        .with_doc("Return self[key]."),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: pointer_setitem,
        },
    )
    .with_doc("Set self[key] to value."),
    MethodDef::method("__delitem__", NativeFn::OneArg(pointer_delitem))
        .with_doc("Delete self[key]."),
    MethodDef::method("__bool__", NativeFn::NoArgs(pointer_bool))
        .with_doc("True if self else False"),
];

// ---------------------------------------------------------------------------------------
// Type creation

/// Creates the ctypes class `_ctypes.<name>` with metaclass `meta`, deriving from `_CData`.
pub fn new_class(
    vm: &mut VmThread,
    name: &'static str,
    doc: &'static str,
    meta: &'static TypeKey,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    let base = vm.registered_type(&CDATA).expect("_CData");
    let metatype = vm.registered_type(meta).expect("metaclass");
    rooted(&mut vm.rt, 4, |rt, values| {
        values.set(0, string::from_str(rt, &format!("_ctypes.{name}"))?);
        values.set(1, super::name(rt, name)?);
        values.set(2, string::from_str(rt, doc)?);
        values.set(3, dict::new(rt)?);
        let namespace = Gc::<dict::Dict>::downcast(values[3]).expect("dict");
        let spec = ForeignTypeSpec {
            name: values[0],
            qualname: values[1],
            module: Value::UNBOUND,
            doc: values[2],
            metatype,
            bases: &[base],
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::IMMUTABLE),
            namespace,
            native_data: Value::UNBOUND,
            c_sizes: None,
        };
        let ty = typeops::new_foreign_type(rt, &spec)?;
        for definition in methods {
            let descriptor = descr::from_method_def(rt, ty, definition)?;
            let key = super::name(rt, definition.name)?;
            dict::setitem(rt, namespace, key, descriptor)?;
        }
        objects::slots::type_modified(rt, ty, objects::slots::Change::Hierarchy)?;
        ty.buffer.set(Some(&BUFFER_PROCS));
        Ok(ty)
    })
}

/// Creates `_CData`, `Structure`, `Union`, `Array`, `_SimpleCData` and `_Pointer`.
pub fn init_types(vm: &mut VmThread) -> PyResult<()> {
    let cdata = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "_CData",
            module: "_ctypes",
            doc: Some("XXX to be provided"),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::DISALLOW_INSTANTIATION),
            methods: CDATA_METHODS,
        },
        &[],
    )?;
    cdata.buffer.set(Some(&BUFFER_PROCS));
    vm.register_type(&CDATA, cdata);
    for (key, name, doc, meta, methods) in [
        (
            &STRUCTURE,
            "Structure",
            "Structure base class",
            &STRUCT_TYPE,
            STRUCT_METHODS,
        ),
        (
            &UNION,
            "Union",
            "Union base class",
            &UNION_TYPE,
            STRUCT_METHODS,
        ),
        (
            &POINTER,
            "_Pointer",
            POINTER_DOC,
            &POINTER_TYPE,
            POINTER_METHODS,
        ),
        (&ARRAY, "Array", ARRAY_DOC, &ARRAY_TYPE, ARRAY_METHODS),
        (
            &SIMPLE,
            "_SimpleCData",
            SIMPLE_DOC,
            &SIMPLE_TYPE,
            SIMPLE_METHODS,
        ),
    ] {
        let ty = new_class(vm, name, doc, meta, methods)?;
        vm.register_type(key, ty);
    }
    Ok(())
}
