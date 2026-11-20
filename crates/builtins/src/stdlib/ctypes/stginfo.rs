//! Per-class storage information (CPython's `StgInfo`) and the ctypes metaclasses:
//! `CType_Type` and its subclasses `PyCStructType`, `UnionType`, `PyCPointerType`,
//! `PyCArrayType`, `PyCSimpleType` and `PyCFuncPtrType` (`_ctypes.c`, `stgdict.c`).
//!
//! A ctypes class's `StgInfo` lives in a hidden native object stored in the class's
//! `Type::native_data` (never inherited, as CPython's type data is not): its presence is
//! CPython's `initialized` flag. The libffi type description sits inline in that object,
//! which never moves, so structure types can point at their fields' descriptions; a
//! structure keeps its field types alive through `field_types`.

use core::cell::{Cell, RefCell, UnsafeCell};
use core::ptr::{self, NonNull};

use abi::{GcHeader, Value, rooted};
use objects::layout::object_of;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, buffer,
    call as pycall, descr, dict, int, list, mro, native, number, string, tuple,
};
use vm::VmThread;

use super::ffi::{self, FfiType};
use super::fields::{self, Accessor, FieldDesc};
use super::{
    ARRAY, ARRAY_TYPE, CTYPE_TYPE, FUNCPTR_TYPE, POINTER_TYPE, SIMPLE, SIMPLE_TYPE, STRUCT_TYPE,
    TYPEFLAG_HASPOINTER, TYPEFLAG_ISPOINTER, UNION_TYPE, cdata, cfield, registered,
};

/// How instances of a class become call arguments (CPython's `paramfunc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Param {
    /// No conversion (abstract or byte-swapped types).
    None,
    /// The value itself (`PyCSimpleType_paramfunc`).
    Simple,
    /// The structure by value (`StructUnionType_paramfunc`).
    StructUnion,
    /// The pointer value (`PyCPointerType_paramfunc`).
    Pointer,
    /// The address of the array (`PyCArrayType_paramfunc`).
    Array,
    /// The function address (`PyCFuncPtrType_paramfunc`).
    FuncPtr,
}

/// A ctypes class's storage information.
pub struct StgInfo {
    owner: Cell<Option<NonNull<GcHeader>>>,
    /// `sizeof` an instance.
    pub size: Cell<isize>,
    /// Alignment of an instance.
    pub align: Cell<isize>,
    /// Number of fields (structures), items (arrays), 1 (pointers) or 0 (simple types).
    pub length: Cell<isize>,
    ffi: UnsafeCell<FfiType>,
    elements: RefCell<Box<[*mut FfiType]>>,
    dummy_pointers: RefCell<Box<[*mut FfiType]>>,
    dummy_structs: RefCell<Box<[FfiType]>>,
    /// The pointed-to or item type (pointers, arrays) or the `_type_` code (simple types);
    /// `UNBOUND` for none.
    pub proto: Cell<Value>,
    /// The conversions of simple types.
    pub accessor: Cell<Option<Accessor>>,
    /// How instances become call arguments.
    pub param: Cell<Param>,
    /// Function types: `_argtypes_` as given (`UNBOUND` for none).
    pub argtypes: Cell<Value>,
    /// Function types: the `from_param` of each argument type.
    pub converters: Cell<Value>,
    /// Function types: `_restype_` (`UNBOUND` for none).
    pub restype: Cell<Value>,
    /// Function types: `_restype_._check_retval_` (`UNBOUND` for none).
    pub checker: Cell<Value>,
    /// `__pointer_type__` (`UNBOUND` until set).
    pub pointer_type: Cell<Value>,
    field_types: Cell<Value>,
    /// Calling convention and `TYPEFLAG_*` bits.
    pub flags: Cell<i32>,
    /// Set once instances exist or the class is used as a field: `_fields_` is final.
    pub dict_final: Cell<bool>,
    /// The PEP 3118 format (`None` for function pointers' unknown items).
    pub format: RefCell<Option<String>>,
    /// The PEP 3118 shape (arrays; `None` otherwise).
    pub shape: RefCell<Option<Vec<isize>>>,
}

impl StgInfo {
    fn new() -> Self {
        Self {
            owner: Cell::new(None),
            size: Cell::new(0),
            align: Cell::new(0),
            length: Cell::new(0),
            ffi: UnsafeCell::new(FfiType::EMPTY),
            elements: RefCell::new(Box::new([])),
            dummy_pointers: RefCell::new(Box::new([])),
            dummy_structs: RefCell::new(Box::new([])),
            proto: Cell::new(Value::UNBOUND),
            accessor: Cell::new(None),
            param: Cell::new(Param::None),
            argtypes: Cell::new(Value::UNBOUND),
            converters: Cell::new(Value::UNBOUND),
            restype: Cell::new(Value::UNBOUND),
            checker: Cell::new(Value::UNBOUND),
            pointer_type: Cell::new(Value::UNBOUND),
            field_types: Cell::new(Value::UNBOUND),
            flags: Cell::new(0),
            dict_final: Cell::new(false),
            format: RefCell::new(None),
            shape: RefCell::new(None),
        }
    }

    /// Stores `value` into one of this record's value cells, behind the write barrier.
    pub fn store(&self, rt: &Rt, cell: &Cell<Value>, value: Value) {
        if let Some(owner) = self.owner.get() {
            rt.barrier_object(owner);
        }
        cell.set(value);
    }

    /// The libffi description of the type (stable while the class lives).
    pub const fn ffi(&self) -> *mut FfiType {
        self.ffi.get()
    }

    /// Replaces the libffi description.
    fn set_ffi(&self, value: FfiType) {
        // SAFETY: nothing borrows the cell's contents across this store; libffi only reads it
        // during calls, which do not overlap class construction.
        unsafe { *self.ffi.get() = value };
    }

    /// The libffi description's type id.
    pub const fn ffi_kind(&self) -> u16 {
        // SAFETY: plain read of the inline description.
        unsafe { (*self.ffi.get()).kind }
    }

    /// The number of dimensions of the PEP 3118 shape.
    pub fn ndim(&self) -> usize {
        self.shape.borrow().as_ref().map_or(0, Vec::len)
    }
}

// SAFETY: every Python reference is in a traced cell; destruction frees only the Rust-owned
// element arrays and strings.
unsafe impl native::NativeObject for StgInfo {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for cell in [
            &self.proto,
            &self.argtypes,
            &self.converters,
            &self.restype,
            &self.checker,
            &self.pointer_type,
            &self.field_types,
        ] {
            tracer.value(cell.get());
        }
    }

    fn external_bytes(&self) -> usize {
        let pointers = self.elements.borrow().len() + self.dummy_pointers.borrow().len();
        pointers * size_of::<usize>()
            + self.dummy_structs.borrow().len() * size_of::<FfiType>()
            + self.format.borrow().as_ref().map_or(0, String::capacity)
            + self
                .shape
                .borrow()
                .as_ref()
                .map_or(0, |shape| shape.capacity() * size_of::<isize>())
    }
}

/// The storage information of the ctypes class `value`; `None` for other values and for
/// abstract ctypes classes (`PyStgInfo_FromType`).
///
/// The record lives as long as the class; callers keep the class alive while they use it.
pub fn from_type<'a>(value: Value) -> Option<&'a StgInfo> {
    let ty = Gc::<Type>::downcast(value)?;
    let holder = ty.native_data.get();
    let info = native::get::<StgInfo>(&holder)?;
    // SAFETY: `native_data` is written once per class and the holder never moves, so the
    // record lives as long as the class, which the caller keeps alive.
    Some(unsafe { &*ptr::from_ref(info) })
}

/// The storage information of the class of `value` (`PyStgInfo_FromObject`).
pub fn from_object<'a>(rt: &Rt, value: Value) -> Option<&'a StgInfo> {
    let ty = rt.type_of(value);
    from_type(ty.value(rt))
}

/// The storage information of a class, or of an instance's class (`PyStgInfo_FromAny`).
pub fn from_any<'a>(rt: &Rt, value: Value) -> Option<&'a StgInfo> {
    if Gc::<Type>::downcast(value).is_some() {
        from_type(value)
    } else {
        from_object(rt, value)
    }
}

/// Creates the storage information of a new ctypes class (`PyStgInfo_Init`).
pub fn init_info<'a>(rt: &mut Rt, class: Value) -> PyResult<&'a StgInfo> {
    let ty = Gc::<Type>::downcast(class).expect("a class");
    let ctype = registered(rt, &CTYPE_TYPE);
    if !mro::is_subtype(ty.ty(), ctype) {
        return Err(rt.raise(
            Exc::SystemError,
            format!("'{}' is not a ctypes class.", ty.display_name()),
        ));
    }
    if from_type(class).is_some() {
        return Err(rt.raise(
            Exc::SystemError,
            format!("StgInfo of '{}' is already initialized.", ty.display_name()),
        ));
    }
    let holder_type = registered(rt, &super::STGINFO);
    let holder = native::alloc(rt, holder_type, StgInfo::new())?;
    let info = native::get::<StgInfo>(&holder).expect("fresh StgInfo");
    info.owner.set(object_of(holder));
    ty.native_data.set(rt, ty, holder);
    Ok(from_type(class).expect("initialized just now"))
}

/// Copies `source` into `target` (`PyCStgInfo_clone`): owned arrays are copied, the pointer
/// type cache is not shared, and the copy is not final.
fn clone_into(rt: &mut Rt, target: &StgInfo, source: &StgInfo) {
    target.size.set(source.size.get());
    target.align.set(source.align.get());
    target.length.set(source.length.get());
    // SAFETY: plain read of the source's inline description.
    let mut description = unsafe { *source.ffi() };
    let elements = source.elements.borrow().clone();
    if !elements.is_empty() {
        description.elements = ptr::null_mut();
    }
    target.set_ffi(description);
    *target.elements.borrow_mut() = elements;
    if !target.elements.borrow().is_empty() {
        let pointer = target.elements.borrow_mut().as_mut_ptr();
        // SAFETY: as in `set_ffi`.
        unsafe { (*target.ffi()).elements = pointer };
    }
    target.store(rt, &target.proto, source.proto.get());
    target.accessor.set(source.accessor.get());
    target.param.set(source.param.get());
    target.store(rt, &target.argtypes, source.argtypes.get());
    target.store(rt, &target.converters, source.converters.get());
    target.store(rt, &target.restype, source.restype.get());
    target.store(rt, &target.checker, source.checker.get());
    target.store(rt, &target.field_types, source.field_types.get());
    target.store(rt, &target.pointer_type, Value::UNBOUND);
    target.flags.set(source.flags.get());
    target.dict_final.set(false);
    target
        .format
        .borrow_mut()
        .clone_from(&source.format.borrow());
    target.shape.borrow_mut().clone_from(&source.shape.borrow());
    sync(rt, target);
}

/// Re-reads the record's owned memory for the heap accounting.
fn sync(rt: &mut Rt, info: &StgInfo) {
    if let Some(owner) = info.owner.get() {
        // SAFETY: the owner header belongs to the live holder object.
        let holder = unsafe { rt.box_object(owner) };
        native::sync_external::<StgInfo>(rt, &holder);
    }
}

/// True when the class `class` derives from `_SimpleCData` through a ctypes base type other
/// than `_SimpleCData` itself, i.e. a subclass of `c_int` (`_ctypes_simple_instance`).
pub fn simple_instance(rt: &mut Rt, class: Value) -> bool {
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return false;
    };
    let simple_meta = registered(rt, &SIMPLE_TYPE);
    if !mro::is_subtype(ty.ty(), simple_meta) {
        return false;
    }
    let simple = registered(rt, &SIMPLE);
    ty.base.get() != Some(simple)
}

/// The PEP 3118 code of a simple type, in standard sizes (`_ctypes_alloc_format_string_for_type`).
fn format_for_code(code: &str, big_endian: bool) -> String {
    let pep = match code {
        "i" => "i",
        "I" => "I",
        "l" => "q",
        "L" => "Q",
        "?" => "?",
        other => other,
    };
    format!("{}{pep}", if big_endian { '>' } else { '<' })
}

/// `"(d0,d1,…)"` for a non-empty shape.
fn shape_prefix(shape: &[isize]) -> String {
    let dims: Vec<String> = shape.iter().map(ToString::to_string).collect();
    format!("({})", dims.join(","))
}

/// The class's `__dict__` (namespace) value.
fn namespace(class: Value) -> Option<Gc<dict::Dict>> {
    Gc::<Type>::downcast(class).and_then(|ty| Gc::<dict::Dict>::downcast(ty.dict.get()))
}

/// `PySequence_Fast(value, message)` as a tuple.
pub fn sequence_fast(
    rt: &mut Rt,
    value: Value,
    message: &'static str,
) -> PyResult<Gc<tuple::Tuple>> {
    if let Some(items) = Gc::<tuple::Tuple>::downcast(value) {
        return Ok(items);
    }
    if let Some(items) = Gc::<list::List>::downcast(value) {
        let count = list::len(items);
        let snapshot: Vec<Value> = (0..count)
            .filter_map(|index| list::item_at(items, index))
            .collect();
        let result = tuple::from_slice(rt, &snapshot)?;
        return Ok(Gc::<tuple::Tuple>::downcast(result).expect("tuple"));
    }
    let class = rt.ty(BuiltinType::Tuple).value(rt);
    match pycall::call(rt, class, &[value], Value::NONE) {
        Ok(result) => Ok(Gc::<tuple::Tuple>::downcast(result).expect("tuple")),
        Err(_) if rt.catch(Exc::TypeError) => Err(rt.raise(Exc::TypeError, message)),
        Err(error) => Err(error),
    }
}

// ---------------------------------------------------------------------------------------
// CType_Type

fn ctype_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = rt.ty(BuiltinType::Object).value(rt);
    let base = super::getattr(rt, object, "__sizeof__")?;
    let base_size = pycall::call(rt, base, &[this], Value::NONE)?;
    let mut size = number::index_isize(rt, base_size, None)?;
    if let Some(info) = from_type(this) {
        if let Some(format) = info.format.borrow().as_ref() {
            size += format.len() as isize + 1;
        }
        if !info.elements.borrow().is_empty() {
            size += (info.length.get() + 1) * size_of::<usize>() as isize;
        }
        size += (info.ndim() * size_of::<isize>()) as isize;
    }
    int::from_i64(rt, size as i64)
}

fn pointer_type_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(info) = from_type(this) else {
        let shown = super::repr_text(rt, this)?;
        return Err(rt.raise(Exc::TypeError, format!("{shown} must have storage info")));
    };
    let value = info.pointer_type.get();
    if !value.is_unbound() {
        return Ok(value);
    }
    let shown = super::repr_text(rt, this)?;
    Err(rt.raise(
        Exc::AttributeError,
        format!("{shown} has no attribute '__pointer_type__'"),
    ))
}

fn pointer_type_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(info) = from_type(this) else {
        let shown = super::repr_text(rt, this)?;
        return Err(rt.raise(Exc::TypeError, format!("{shown} must have storage info")));
    };
    info.store(rt, &info.pointer_type, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

fn ctype_repeat(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    if !count.is_int_or_bool() && rt.type_of(count).slot(Slot::Index).is_none() {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let length = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    if length < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("Array length must be >= 0, not {length}"),
        ));
    }
    array_type_from_ctype(rt, this, length)
}

/// `itemtype * length`, cached (`PyCArrayType_from_ctype`).
pub fn array_type_from_ctype(rt: &mut Rt, item: Value, length: isize) -> PyResult<Value> {
    let cache = Gc::<dict::Dict>::downcast(super::array_cache(rt)).expect("array cache");
    rooted(rt, 4, |rt, values| {
        values.set(0, int::from_i64(rt, length as i64)?);
        values.set(1, tuple::from_slice(rt, &[item, values[0]])?);
        if let Some(found) = dict::lookup(rt, cache, values[1])? {
            return Ok(found);
        }
        let Some(item_type) = Gc::<Type>::downcast(item) else {
            return Err(rt.raise(Exc::TypeError, "Expected a type object"));
        };
        let shown = item_type.display_name().to_string();
        let shown: String = shown.chars().take(200).collect();
        values.set(2, string::from_str(rt, &format!("{shown}_Array_{length}"))?);
        let array = registered(rt, &ARRAY).value(rt);
        let bases = tuple::from_slice(rt, &[array])?;
        values.set(3, bases);
        let namespace = dict::new(rt)?;
        let ns = Gc::<dict::Dict>::downcast(namespace).expect("dict");
        values.set(3, namespace);
        let key = super::name(rt, "_length_")?;
        dict::setitem(rt, ns, key, values[0])?;
        let key = super::name(rt, "_type_")?;
        dict::setitem(rt, ns, key, item)?;
        let meta = registered(rt, &ARRAY_TYPE).value(rt);
        let result = pycall::call(rt, meta, &[values[2], bases, namespace], Value::NONE)?;
        dict::setitem(rt, cache, values[1], result)?;
        Ok(result)
    })
}

static CTYPE_METHODS: &[MethodDef] = &[
    MethodDef::method("__sizeof__", NativeFn::NoArgs(ctype_sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\nReturn memory consumption of the type object."),
    MethodDef::getset("__pointer_type__", pointer_type_get, pointer_type_set),
    MethodDef::method("__mul__", NativeFn::OneArg(ctype_repeat)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(ctype_repeat)).as_sequence_slot(),
];

// ---------------------------------------------------------------------------------------
// CDataType methods (shared by the metaclasses)

fn abstract_class(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::TypeError, "abstract class")
}

fn from_address(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if !fields::is_int(rt, value) {
        return Err(rt.raise(Exc::TypeError, "integer expected"));
    }
    let buffer = super::as_pointer(rt, value)?;
    cdata::at_address(rt, this, buffer)
}

fn offset_arg(rt: &mut Rt, args: &[Value]) -> PyResult<isize> {
    let offset =
        super::super::clinic::ssize(rt, args.get(1).copied().unwrap_or(Value::MISSING), 0)?;
    if offset < 0 {
        return Err(rt.raise(Exc::ValueError, "offset cannot be negative"));
    }
    Ok(offset)
}

fn check_buffer_size(rt: &mut Rt, length: isize, offset: isize, size: isize) -> PyResult<()> {
    if size > length - offset {
        // CPython formats the required end as a Py_ssize_t, even if that display wraps.
        return Err(rt.raise(
            Exc::ValueError,
            format_args!(
                "Buffer size too small ({length} instead of at least {} bytes)",
                offset.wrapping_add(size)
            ),
        ));
    }
    Ok(())
}

fn audit_buffer(rt: &mut Rt, data: *const u8, length: isize, offset: isize) -> PyResult<()> {
    let address = super::from_pointer(rt, data)?;
    let length = int::from_i64(rt, length as i64)?;
    let offset = int::from_i64(rt, offset as i64)?;
    super::audit(rt, "ctypes.cdata/buffer", &[address, length, offset])
}

fn from_buffer(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(info) = from_type(this) else {
        return Err(abstract_class(rt));
    };
    let offset = offset_arg(rt, args)?;
    let view = buffer::memoryview(rt, args[0])?;
    rooted(rt, 2, |rt, values| {
        values.set(0, view);
        let (data, length, readonly, contiguous) = {
            let parts = buffer::raw_parts(&view).expect("fresh memoryview");
            let mut stride = parts.itemsize as isize;
            let mut contiguous = true;
            for (&size, &step) in parts.shape.iter().zip(parts.strides).rev() {
                if size > 1 && step != stride {
                    contiguous = false;
                }
                stride *= size as isize;
            }
            (
                parts.buf,
                parts.len as isize,
                parts.readonly,
                contiguous || parts.len == 0,
            )
        };
        if readonly {
            return Err(rt.raise(Exc::TypeError, "underlying buffer is not writable"));
        }
        if !contiguous {
            return Err(rt.raise(Exc::TypeError, "underlying buffer is not C contiguous"));
        }
        check_buffer_size(rt, length, offset, info.size.get())?;
        audit_buffer(rt, data, length, offset)?;
        values.set(
            1,
            cdata::at_address(rt, this, data.wrapping_offset(offset))?,
        );
        cdata::keep_ref(rt, values[1], -1, view)?;
        Ok(values[1])
    })
}

fn from_buffer_copy(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    // Argument Clinic acquires PyBUF_SIMPLE before converting the offset with __index__.
    buffer::with_contiguous_export(rt, args[0], |rt, span| {
        let offset = offset_arg(rt, args)?;
        let info = from_type(this).ok_or_else(|| abstract_class(rt))?;
        let length = span.len() as isize;
        let size = info.size.get();
        check_buffer_size(rt, length, offset, size)?;
        audit_buffer(rt, span.cast(), length, offset)?;
        let result = cdata::generic_new(rt, this)?;
        let target = cdata::get(&result).expect("fresh CData");
        let allocated = target.size.get();
        // An audit hook can finish the layout of a previously incomplete ctypes class.
        if allocated != size {
            check_buffer_size(rt, length, offset, allocated)?;
        }
        // SAFETY: the export is still pinned, offset and allocated fit its span, and the
        // new CData owns a disjoint block of allocated bytes. No callback runs during copy.
        unsafe {
            ptr::copy_nonoverlapping(
                span.cast::<u8>().add(offset as usize),
                target.ptr.get(),
                allocated as usize,
            );
        }
        Ok(result)
    })
}

fn in_dll(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (dll, symbol) = (args[0], args[1]);
    let Some(text) = Gc::<string::Str>::downcast(symbol) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "in_dll() argument 2 must be str, not {}",
                rt.arg_type_name(symbol)
            ),
        ));
    };
    let text = text.to_string();
    super::audit(rt, "ctypes.dlsym", &[dll, symbol])?;
    let handle = super::getattr(rt, dll, "_handle")?;
    if !fields::is_int(rt, handle) {
        return Err(rt.raise(
            Exc::TypeError,
            "the _handle attribute of the second argument must be an integer",
        ));
    }
    let Ok(handle) = super::as_pointer(rt, handle) else {
        rt.clear_exception();
        return Err(rt.raise(
            Exc::ValueError,
            "could not convert the _handle attribute to a pointer",
        ));
    };
    let Ok(symbol_c) = std::ffi::CString::new(text.clone()) else {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    };
    // SAFETY: clears the previous error; no preconditions.
    unsafe { libc::dlerror() };
    // SAFETY: a handle from `dlopen` (as C trusts) and a NUL-terminated name.
    let address = unsafe { libc::dlsym(handle.cast(), symbol_c.as_ptr()) };
    if !address.is_null() {
        return cdata::at_address(rt, this, address.cast());
    }
    // SAFETY: no preconditions; the result is null or a C string.
    let message = unsafe { libc::dlerror() };
    if !message.is_null() {
        // SAFETY: non-null `dlerror` results are NUL-terminated strings.
        let data = unsafe { core::ffi::CStr::from_ptr(message) }
            .to_bytes()
            .to_vec();
        let errors = super::name(rt, "surrogateescape")?;
        let text = objects::bytes::decode(rt, &data, Value::MISSING, errors)?;
        return Err(rt.raise(Exc::ValueError, objects::ErrArg::Value(text)));
    }
    Err(rt.raise(Exc::ValueError, format!("symbol '{text}' not found")))
}

/// `CDataType.from_param` (structures, unions, arrays, function pointers).
pub fn cdata_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if typeops::isinstance(rt, value, this)? {
        return Ok(value);
    }
    let class_name =
        Gc::<Type>::downcast(this).map_or_else(String::new, |ty| ty.display_name().to_string());
    if let Some(argument) = super::call::carg(&value) {
        let object = argument.obj.get();
        if let Some(info) = from_type(this)
            && !object.is_unbound()
            && !object.is_none()
            && !info.proto.get().is_unbound()
            && typeops::isinstance(rt, object, info.proto.get())?
        {
            return Ok(value);
        }
        let shown = if object.is_unbound() {
            "???".to_owned()
        } else {
            rt.type_name(object).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("expected {class_name} instance instead of pointer to {shown}"),
        ));
    }
    if let Some(parameter) = super::getattr_opt(rt, value, "_as_parameter_")? {
        rt.check_native_stack(" while processing _as_parameter_")?;
        return cdata_from_param(rt, this, parameter);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "expected {class_name} instance instead of {}",
            rt.type_name(value)
        ),
    ))
}

const FROM_PARAM_DOC: &str =
    "from_param($self, value, /)\n--\n\nConvert a Python object into a function call parameter.";

macro_rules! cdatatype_methods {
    ($from_param:expr) => {
        [
            MethodDef::method("from_param", NativeFn::OneArg($from_param)).with_doc(FROM_PARAM_DOC),
            MethodDef::method("from_address", NativeFn::OneArg(from_address)).with_doc(
                "from_address($self, value, /)\n--\n\nC.from_address(integer) -> C instance\n\nAccess a C instance at the specified address.",
            ),
            MethodDef::method("from_buffer", NativeFn::Positional { min: 1, max: 2, f: from_buffer }).with_doc(
                "from_buffer($self, obj, offset=0, /)\n--\n\nC.from_buffer(object, offset=0) -> C instance\n\nCreate a C instance from a writeable buffer.",
            ),
            MethodDef::method("from_buffer_copy", NativeFn::Positional { min: 1, max: 2, f: from_buffer_copy }).with_doc(
                "from_buffer_copy($self, buffer, offset=0, /)\n--\n\nC.from_buffer_copy(object, offset=0) -> C instance\n\nCreate a C instance from a readable buffer.",
            ),
            MethodDef::method("in_dll", NativeFn::Positional { min: 2, max: 2, f: in_dll }).with_doc(
                "in_dll($self, dll, name, /)\n--\n\nC.in_dll(dll, name) -> C instance\n\nAccess a C instance in a dll.",
            ),
        ]
    };
}

// ---------------------------------------------------------------------------------------
// PyCStructType / UnionType

fn struct_union_init(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ns = namespace(this).expect("class namespace");
    let abstract_key = super::name(rt, "_abstract_")?;
    if dict::contains(rt, ns, abstract_key)? {
        return Ok(Value::NONE);
    }
    let info = init_info(rt, this)?;
    *info.format.borrow_mut() = Some("B".to_owned());
    info.param.set(Param::StructUnion);
    let fields_key = super::name(rt, "_fields_")?;
    if let Some(fields) = dict::lookup(rt, ns, fields_key)? {
        // Through the metaclass's __setattr__, which lays the fields out.
        objects::attribute::setattr(rt, this, fields_key, fields)?;
        return Ok(Value::NONE);
    }
    let ty = Gc::<Type>::downcast(this).expect("class");
    let Some(base) = ty.base.get() else {
        return Ok(Value::NONE);
    };
    if let Some(base_info) = from_type(base.value(rt)) {
        clone_into(rt, info, base_info);
        base_info.dict_final.set(true);
    }
    Ok(Value::NONE)
}

fn struct_init(rt: &mut Rt, this: Value, _: &[Value], _: Value) -> PyResult<Value> {
    struct_union_init(rt, this)
}

fn union_init(rt: &mut Rt, this: Value, _: &[Value], _: Value) -> PyResult<Value> {
    struct_union_init(rt, this)
}

fn struct_union_setattr(
    rt: &mut Rt,
    this: Value,
    key: Value,
    value: Option<Value>,
    is_struct: bool,
) -> PyResult<()> {
    if Gc::<string::Str>::downcast(key).is_some() && super::text(key) == "_fields_" {
        update_stginfo(rt, this, value, is_struct)?;
    }
    let ty = Gc::<Type>::downcast(this).expect("class");
    typeops::type_setattr(rt, ty, key, value)
}

fn struct_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    struct_union_setattr(rt, this, args[0], Some(args[1]), true)?;
    Ok(Value::NONE)
}

fn struct_delattr(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    struct_union_setattr(rt, this, key, None, true)?;
    Ok(Value::NONE)
}

fn union_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    struct_union_setattr(rt, this, args[0], Some(args[1]), false)?;
    Ok(Value::NONE)
}

fn union_delattr(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    struct_union_setattr(rt, this, key, None, false)?;
    Ok(Value::NONE)
}

/// The largest structure libffi may pass in registers, whose arrays it must see element by
/// element.
#[cfg(target_arch = "aarch64")]
const MAX_STRUCT_SIZE: isize = 32;
/// The largest structure libffi may pass in registers, whose arrays it must see element by
/// element.
#[cfg(not(target_arch = "aarch64"))]
const MAX_STRUCT_SIZE: isize = 16;

/// Lays out `_fields_` through `ctypes._layout.get_layout` and fills the storage
/// information (`PyCStructUnionType_update_stginfo`).
fn update_stginfo(
    rt: &mut Rt,
    class: Value,
    fields: Option<Value>,
    is_struct: bool,
) -> PyResult<()> {
    let Some(fields) = fields else {
        return Ok(());
    };
    let Some(info) = from_type(class) else {
        return Err(rt.raise(Exc::TypeError, "ctypes state is not initialized"));
    };
    let ty = Gc::<Type>::downcast(class).expect("class");
    let base = ty.base.get().map_or(Value::NONE, |base| base.value(rt));
    let base_info = from_type(base);
    if info.dict_final.get() {
        return Err(rt.raise(Exc::AttributeError, "_fields_ is final"));
    }
    rooted(rt, 4, |rt, values| {
        let module = rt.import_module("ctypes._layout")?;
        let function = super::getattr(rt, module, "get_layout")?;
        let is_struct_name = super::name(rt, "is_struct")?;
        let base_name = super::name(rt, "base")?;
        values.set(0, tuple::from_slice(rt, &[is_struct_name, base_name])?);
        let base_argument = if base_info.is_some() {
            base
        } else {
            Value::NONE
        };
        let layout = pycall::call(
            rt,
            function,
            &[class, fields, Value::from_bool(is_struct), base_argument],
            values[0],
        )?;
        values.set(1, layout);
        let align = super::getattr(rt, layout, "align")?;
        let total_align = number::index_isize(rt, align, Some(Exc::OverflowError))?;
        if total_align < 0 {
            return Err(rt.raise(Exc::ValueError, "align must be a non-negative integer"));
        }
        let size = super::getattr(rt, layout, "size")?;
        let total_size = number::index_isize(rt, size, Some(Exc::OverflowError))?;
        if total_size < 0 {
            return Err(rt.raise(Exc::ValueError, "size must be a non-negative integer"));
        }
        let format = super::getattr(rt, layout, "format_spec")?;
        if Gc::<string::Str>::downcast(format).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "bad argument type for built-in operation: {}",
                    rt.type_name(format)
                ),
            ));
        }
        *info.format.borrow_mut() = Some(super::text(format));
        let layout_fields = super::getattr(rt, layout, "fields")?;
        let layout_fields = sequence_fast(rt, layout_fields, "fields must be a sequence")?;
        values.set(2, layout_fields.value(rt));
        let count = tuple::len(layout_fields);
        let offset = base_info.map_or(0, |base| base.length.get().max(0) as usize);
        let mut elements = vec![ptr::null_mut::<FfiType>(); offset + count + 1].into_boxed_slice();
        if let Some(base_info) = base_info {
            let base_elements = base_info.elements.borrow();
            let copied = offset.min(base_elements.len());
            elements[..copied].copy_from_slice(&base_elements[..copied]);
        }
        let mut arrays_seen = false;
        let mut field_types = Vec::with_capacity(count);
        for index in 0..count {
            let property = tuple::item(layout_fields, index);
            let Some(field) = cfield::get(&property) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "fields must be of type CField, got {}",
                        rt.type_name(property)
                    ),
                ));
            };
            if field.index.get() != index as isize {
                let shown = super::repr_text(rt, field.name.get())?;
                return Err(rt.raise(
                    Exc::ValueError,
                    format!(
                        "field {shown} index mismatch (expected {index}, got {})",
                        field.index.get()
                    ),
                ));
            }
            let proto = field.proto.get();
            if super::type_instance_of(rt, proto, &ARRAY_TYPE) {
                arrays_seen = true;
            }
            let field_info = from_type(proto).expect("CField types have storage info");
            elements[offset + index] = field_info.ffi();
            if field_info.flags.get() & (TYPEFLAG_ISPOINTER | TYPEFLAG_HASPOINTER) != 0 {
                info.flags.set(info.flags.get() | TYPEFLAG_HASPOINTER);
            }
            field_info.dict_final.set(true);
            field_types.push(proto);
            objects::attribute::setattr(rt, class, field.name.get(), property)?;
        }
        values.set(3, tuple::from_slice(rt, &field_types)?);
        info.store(rt, &info.field_types, values[3]);
        *info.elements.borrow_mut() = elements;
        let pointer = info.elements.borrow_mut().as_mut_ptr();
        info.set_ffi(FfiType {
            size: total_size as usize,
            alignment: total_align as u16,
            kind: ffi::TYPE_STRUCT,
            elements: pointer,
        });
        info.size.set(total_size);
        info.align.set(total_align);
        info.length.set((offset + count) as isize);
        if arrays_seen && total_size <= MAX_STRUCT_SIZE {
            replace_array_elements(rt, info, layout_fields, offset, base_info)?;
        }
        sync(rt, info);
        if info.dict_final.get() {
            return Err(rt.raise(
                Exc::AttributeError,
                "Structure or union cannot contain itself",
            ));
        }
        info.dict_final.set(true);
        make_anon_fields(rt, class)
    })
}

/// Describes array fields of a small structure element by element, so libffi passes the
/// structure in registers correctly (`_replace_array_elements`, bpo-22273).
fn replace_array_elements(
    rt: &mut Rt,
    info: &StgInfo,
    layout_fields: Gc<tuple::Tuple>,
    offset: usize,
    base_info: Option<&StgInfo>,
) -> PyResult<()> {
    let count = tuple::len(layout_fields);
    let mut pointer_count = 0;
    let mut struct_count = 0;
    for index in 0..count {
        let item = tuple::item(layout_fields, index);
        let field = cfield::get(&item).expect("CField");
        let proto = field.proto.get();
        let field_info = from_type(proto).expect("field type info");
        if super::type_instance_of(rt, proto, &ARRAY_TYPE) {
            if from_type(field_info.proto.get()).is_none() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("second item in _fields_ tuple (index {index}) must be a C type"),
                ));
            }
            struct_count += 1;
            pointer_count += field_info.length.get().max(0) as usize + 1;
        }
    }
    let mut elements = vec![ptr::null_mut::<FfiType>(); offset + count + 1].into_boxed_slice();
    let mut dummies = vec![ptr::null_mut::<FfiType>(); pointer_count].into_boxed_slice();
    let mut structs = vec![FfiType::EMPTY; struct_count].into_boxed_slice();
    if let Some(base_info) = base_info {
        let base_elements = base_info.elements.borrow();
        let copied = offset.min(base_elements.len());
        elements[..copied].copy_from_slice(&base_elements[..copied]);
    }
    let mut dummy_index = 0;
    let mut struct_index = 0;
    for index in 0..count {
        let item = tuple::item(layout_fields, index);
        let field = cfield::get(&item).expect("CField");
        let proto = field.proto.get();
        let field_info = from_type(proto).expect("field type info");
        if !super::type_instance_of(rt, proto, &ARRAY_TYPE) {
            elements[offset + index] = field_info.ffi();
            continue;
        }
        let length = field_info.length.get().max(0) as usize;
        let item_info = from_type(field_info.proto.get()).expect("checked above");
        // SAFETY: plain read of the item type's inline description.
        let item = unsafe { *item_info.ffi() };
        let start = dummy_index;
        for _ in 0..length {
            dummies[dummy_index] = item_info.ffi();
            dummy_index += 1;
        }
        dummies[dummy_index] = ptr::null_mut();
        dummy_index += 1;
        structs[struct_index] = FfiType {
            size: length * item.size,
            alignment: item.alignment,
            kind: ffi::TYPE_STRUCT,
            elements: dummies[start..].as_mut_ptr(),
        };
        elements[offset + index] = &raw mut structs[struct_index];
        struct_index += 1;
    }
    *info.dummy_structs.borrow_mut() = structs;
    *info.dummy_pointers.borrow_mut() = dummies;
    *info.elements.borrow_mut() = elements;
    let pointer = info.elements.borrow_mut().as_mut_ptr();
    // SAFETY: as in `set_ffi`.
    unsafe { (*info.ffi()).elements = pointer };
    Ok(())
}

/// Installs the fields of `_anonymous_` members into the class (`MakeAnonFields`).
fn make_anon_fields(rt: &mut Rt, class: Value) -> PyResult<()> {
    let Some(anonymous) = super::getattr_opt(rt, class, "_anonymous_")? else {
        return Ok(());
    };
    let names = sequence_fast(rt, anonymous, "_anonymous_ must be a sequence")?;
    for index in 0..tuple::len(names) {
        let field_name = tuple::item(names, index);
        let descriptor = objects::attribute::getattr(rt, class, field_name)?;
        let exact = rt.type_of(descriptor) == registered(rt, &super::CFIELD);
        let Some(field) = cfield::get(&descriptor).filter(|_| exact) else {
            return Err(rt.raise(
                Exc::AttributeError,
                format!(
                    "'{}' is specified in _anonymous_ but not in _fields_",
                    super::text(field_name)
                ),
            ));
        };
        field.anonymous.set(true);
        make_fields(
            rt,
            class,
            descriptor,
            field.index.get(),
            field.byte_offset.get(),
        )?;
    }
    Ok(())
}

/// Copies the fields of the anonymous member `descriptor` into `class`, offset by its
/// position (`MakeFields`).
fn make_fields(
    rt: &mut Rt,
    class: Value,
    descriptor: Value,
    index: isize,
    offset: isize,
) -> PyResult<()> {
    let proto = cfield::get(&descriptor).expect("CField").proto.get();
    let fields = super::getattr(rt, proto, "_fields_")?;
    let list = sequence_fast(rt, fields, "_fields_ must be a sequence")?;
    let cfield_type = registered(rt, &super::CFIELD);
    for position in 0..tuple::len(list) {
        let pair = tuple::item(list, position);
        let Some(pair) =
            Gc::<tuple::Tuple>::downcast(pair).filter(|pair| (2..=3).contains(&tuple::len(*pair)))
        else {
            return Err(rt.raise(
                Exc::TypeError,
                "_fields_ must be a sequence of (name, C type) pairs",
            ));
        };
        let field_name = tuple::item(pair, 0);
        let inner = objects::attribute::getattr(rt, proto, field_name)?;
        if rt.type_of(inner) != cfield_type {
            return Err(rt.raise(Exc::TypeError, "unexpected type"));
        }
        let inner_field = cfield::get(&inner).expect("CField");
        if inner_field.anonymous.get() {
            make_fields(
                rt,
                class,
                inner,
                index + inner_field.index.get(),
                offset + inner_field.byte_offset.get(),
            )?;
            continue;
        }
        let copy = cfield::copy_shifted(rt, inner, index, offset)?;
        objects::attribute::setattr(rt, class, field_name, copy)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// PyCPointerType

/// Sets the pointed-to type of a pointer class (`PyCPointerType_SetProto`).
fn set_proto(rt: &mut Rt, class: Value, info: &StgInfo, proto: Value) -> PyResult<()> {
    if Gc::<Type>::downcast(proto).is_none() {
        return Err(rt.raise(Exc::TypeError, "_type_ must be a type"));
    }
    let Some(proto_info) = from_type(proto) else {
        let shown = super::repr_text(rt, proto)?;
        return Err(rt.raise(Exc::TypeError, format!("{shown} must have storage info")));
    };
    info.store(rt, &info.proto, proto);
    if proto_info.pointer_type.get().is_unbound() {
        proto_info.store(rt, &proto_info.pointer_type, class);
    }
    let current = proto_info
        .format
        .borrow()
        .clone()
        .unwrap_or_else(|| "B".to_owned());
    let format = match proto_info.shape.borrow().as_ref() {
        Some(shape) => format!("&{}{current}", shape_prefix(shape)),
        None => format!("&{current}"),
    };
    *info.format.borrow_mut() = Some(format);
    sync(rt, info);
    Ok(())
}

fn pointer_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    if positional < 3 {
        return Err(rt.raise(Exc::IndexError, "tuple index out of range"));
    }
    let typedict = args[2];
    let info = init_info(rt, this)?;
    info.size.set(size_of::<usize>() as isize);
    info.align.set(fields::known("P").align());
    info.length.set(1);
    // SAFETY: plain read of libffi's static pointer type.
    info.set_ffi(unsafe { *ffi::ptr_of(&ffi::ffi_type_pointer) });
    info.param.set(Param::Pointer);
    info.flags.set(info.flags.get() | TYPEFLAG_ISPOINTER);
    let Some(namespace) = Gc::<dict::Dict>::downcast(typedict) else {
        return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
    };
    let key = super::name(rt, "_type_")?;
    if let Some(proto) = dict::lookup(rt, namespace, key)? {
        set_proto(rt, this, info, proto)?;
    }
    Ok(Value::NONE)
}

fn pointer_set_type(rt: &mut Rt, this: Value, proto: Value) -> PyResult<Value> {
    let Some(info) = from_type(this) else {
        return Err(abstract_class(rt));
    };
    set_proto(rt, this, info, proto)?;
    super::setattr(rt, this, "_type_", proto)?;
    Ok(Value::NONE)
}

fn pointer_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if value.is_none() {
        return Ok(value);
    }
    let Some(info) = from_type(this) else {
        return Err(abstract_class(rt));
    };
    let proto = info.proto.get();
    if proto.is_unbound() {
        return Err(rt.raise(
            Exc::TypeError,
            "cannot convert argument: POINTER _type_ type is not set",
        ));
    }
    if typeops::isinstance(rt, value, proto)? {
        return super::call::byref_value(rt, value);
    }
    if super::instance_of(rt, value, &super::POINTER) || super::instance_of(rt, value, &ARRAY) {
        let other = from_object(rt, value).expect("pointer and array instances have storage info");
        if typeops::issubclass(rt, other.proto.get(), proto)? {
            return Ok(value);
        }
    }
    cdata_from_param(rt, this, value)
}

// ---------------------------------------------------------------------------------------
// PyCArrayType

fn array_init(rt: &mut Rt, this: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let Some(length_attr) = super::getattr_opt(rt, this, "_length_")? else {
        return Err(rt.raise(
            Exc::AttributeError,
            "class must define a '_length_' attribute",
        ));
    };
    if !fields::is_int(rt, length_attr) {
        return Err(rt.raise(
            Exc::TypeError,
            "The '_length_' attribute must be an integer",
        ));
    }
    if int::is_negative(length_attr) {
        return Err(rt.raise(
            Exc::ValueError,
            "The '_length_' attribute must not be negative",
        ));
    }
    let length = match number::index_isize(rt, length_attr, Some(Exc::OverflowError)) {
        Ok(length) => length,
        Err(_) if rt.catch(Exc::OverflowError) => {
            return Err(rt.raise(Exc::OverflowError, "The '_length_' attribute is too large"));
        }
        Err(error) => return Err(error),
    };
    let Some(type_attr) = super::getattr_opt(rt, this, "_type_")? else {
        return Err(rt.raise(
            Exc::AttributeError,
            "class must define a '_type_' attribute",
        ));
    };
    let info = init_info(rt, this)?;
    let Some(item_info) = from_type(type_attr) else {
        return Err(rt.raise(Exc::TypeError, "_type_ must have storage info"));
    };
    *info.format.borrow_mut() = Some(
        item_info
            .format
            .borrow()
            .clone()
            .unwrap_or_else(|| "B".to_owned()),
    );
    let mut shape = vec![length];
    if let Some(item_shape) = item_info.shape.borrow().as_ref() {
        shape.extend_from_slice(item_shape);
    }
    *info.shape.borrow_mut() = Some(shape);
    let item_size = item_info.size.get();
    if item_size != 0 && length > isize::MAX / item_size {
        return Err(rt.raise(Exc::OverflowError, "array too large"));
    }
    if item_info.flags.get() & (TYPEFLAG_ISPOINTER | TYPEFLAG_HASPOINTER) != 0 {
        info.flags.set(info.flags.get() | TYPEFLAG_HASPOINTER);
    }
    info.size.set(item_size * length);
    info.align.set(item_info.align.get());
    info.length.set(length);
    info.store(rt, &info.proto, type_attr);
    info.param.set(Param::Array);
    // SAFETY: plain read of libffi's static pointer type.
    info.set_ffi(unsafe { *ffi::ptr_of(&ffi::ffi_type_pointer) });
    sync(rt, info);
    let ty = Gc::<Type>::downcast(this).expect("class");
    let item_accessor = item_info.accessor.get();
    let getsets: &'static [MethodDef] =
        if item_accessor.is_some_and(|accessor| accessor.is_native("c")) {
            cdata::CHAR_ARRAY_GETSETS
        } else if item_accessor.is_some_and(|accessor| accessor.is_native("u")) {
            cdata::WCHAR_ARRAY_GETSETS
        } else {
            &[]
        };
    for definition in getsets {
        let descriptor = descr::from_method_def(rt, ty, definition)?;
        let key = super::name(rt, definition.name)?;
        typeops::type_setattr(rt, ty, key, Some(descriptor))?;
    }
    Ok(Value::NONE)
}

// ---------------------------------------------------------------------------------------
// PyCSimpleType

/// Copies a predefined type's libffi description into a class's record.
fn set_simple_ffi(info: &StgInfo, desc: &'static FieldDesc) {
    // SAFETY: plain read of libffi's static type (complex types keep pointing at libffi's
    // static element arrays).
    info.set_ffi(unsafe { *(desc.ffi)() });
    info.align.set(desc.align());
    info.length.set(0);
    info.size.set(desc.size());
}

fn simple_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional != 1 && positional != 3 {
        return Err(rt.raise(Exc::TypeError, "type.__init__() takes 1 or 3 arguments"));
    }
    let Some(proto) = super::getattr_opt(rt, this, "_type_")? else {
        return Err(rt.raise(
            Exc::AttributeError,
            "class must define a '_type_' attribute",
        ));
    };
    if Gc::<string::Str>::downcast(proto).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "class must define a '_type_' string attribute",
        ));
    }
    let code = super::text(proto);
    let Some(desc) = fields::lookup(&code) else {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "class must define a '_type_' attribute which must be\none of these characters: '{}',\nor one of these strings: {}.",
                fields::SIMPLE_TYPE_CHARS,
                fields::COMPLEX_TYPE_FORMATS
            ),
        ));
    };
    let info = init_info(rt, this)?;
    set_simple_ffi(info, desc);
    info.accessor.set(Some(Accessor::native(desc)));
    *info.format.borrow_mut() = Some(format_for_code(&code, cfg!(target_endian = "big")));
    info.param.set(Param::Simple);
    info.store(rt, &info.proto, proto);
    let ty = Gc::<Type>::downcast(this).expect("class");
    let simple = registered(rt, &SIMPLE);
    if ty.base.get() == Some(simple) {
        let from_param: Option<&'static MethodDef> = match code.as_str() {
            "z" => Some(&super::call::C_CHAR_P_FROM_PARAM),
            "Z" => Some(&super::call::C_WCHAR_P_FROM_PARAM),
            "P" => Some(&super::call::C_VOID_P_FROM_PARAM),
            _ => None,
        };
        if matches!(code.as_str(), "z" | "Z" | "P" | "s" | "X" | "O") {
            info.flags.set(info.flags.get() | TYPEFLAG_ISPOINTER);
        }
        if let Some(definition) = from_param {
            let method = descr::from_method_def(rt, ty, definition)?;
            let ns = namespace(this).expect("class namespace");
            let key = super::name(rt, definition.name)?;
            dict::setitem(rt, ns, key, method)?;
            objects::slots::type_modified(rt, ty, objects::slots::Change::Attribute)?;
        }
    }
    sync(rt, info);
    let meta = registered(rt, &SIMPLE_TYPE);
    if ty.ty() == meta
        && let Some(swapped_accessor) = Accessor::swapped(desc)
    {
        let swapped = create_swapped_type(
            rt,
            this,
            &args[..positional],
            kwnames_slice(args, positional),
            kwnames,
        )?;
        rooted(rt, 1, |rt, values| {
            values.set(0, swapped);
            let swapped_info = init_info(rt, swapped)?;
            set_simple_ffi(swapped_info, desc);
            swapped_info.accessor.set(Some(swapped_accessor));
            swapped_info.store(rt, &swapped_info.proto, proto);
            let own = info.format.borrow().clone().unwrap_or_default();
            *swapped_info.format.borrow_mut() = Some(format!(">{}", &own[1..]));
            sync(rt, swapped_info);
            super::setattr(rt, this, "__ctype_be__", swapped)?;
            super::setattr(rt, this, "__ctype_le__", this)?;
            super::setattr(rt, swapped, "__ctype_le__", this)?;
            super::setattr(rt, swapped, "__ctype_be__", swapped)?;
            Ok(())
        })?;
    }
    Ok(Value::NONE)
}

/// The keyword values that follow the positional arguments.
fn kwnames_slice(args: &[Value], positional: usize) -> &[Value] {
    &args[positional..]
}

/// `type.__new__(meta, name + "_be", bases, namespace)` without running `__init__`
/// (`CreateSwappedType`).
fn create_swapped_type(
    rt: &mut Rt,
    class: Value,
    positional: &[Value],
    keywords: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let meta = Gc::<Type>::downcast(class).expect("class").ty().value(rt);
    rooted(rt, 2, |rt, values| {
        let name = positional.first().copied().unwrap_or(Value::NONE);
        let shown = super::text(name);
        values.set(0, string::from_str(rt, &format!("{shown}_be"))?);
        let type_class = rt.ty(BuiltinType::Type).value(rt);
        values.set(1, super::getattr(rt, type_class, "__new__")?);
        let mut arguments = vec![meta, values[0]];
        arguments.extend_from_slice(positional.get(1..).unwrap_or(&[]));
        arguments.extend_from_slice(keywords);
        pycall::call(rt, values[1], &arguments, kwnames)
    })
}

/// `PyCSimpleType.from_param`.
pub fn simple_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if typeops::isinstance(rt, value, this)? {
        return Ok(value);
    }
    let Some(info) = from_type(this) else {
        return Err(abstract_class(rt));
    };
    let code = super::text(info.proto.get());
    let desc = fields::known(&code);
    if let Ok(argument) = super::call::new_carg_from_value(rt, desc, value, info.size.get()) {
        return Ok(argument);
    }
    let exception = rt.take_exception();
    if let Some(parameter) = super::getattr_opt(rt, value, "_as_parameter_")? {
        rt.check_native_stack(" while processing _as_parameter_")?;
        return simple_from_param(rt, this, parameter);
    }
    if exception.is_none() {
        Err(rt.raise(Exc::TypeError, "wrong type"))
    } else {
        Err(rt.raise_value(exception))
    }
}

// ---------------------------------------------------------------------------------------
// PyCFuncPtrType

/// The `from_param` methods of `_argtypes_` (`converters_from_argtypes`).
pub fn converters_from_argtypes(rt: &mut Rt, argtypes: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::Tuple).value(rt);
    let Ok(items) = pycall::call(rt, class, &[argtypes], Value::NONE) else {
        rt.clear_exception();
        return Err(rt.raise(Exc::TypeError, "_argtypes_ must be a sequence of types"));
    };
    let items = Gc::<tuple::Tuple>::downcast(items).expect("tuple");
    let count = tuple::len(items);
    if count > super::MAX_ARGCOUNT {
        let error = registered(rt, &super::ARGUMENT_ERROR);
        return Err(rt.raise_class(
            error,
            format!(
                "_argtypes_ has too many arguments ({count}), maximum is {}",
                super::MAX_ARGCOUNT
            ),
        ));
    }
    rooted(rt, count + 1, |rt, values| {
        let (mut slots, mut rest) = values.split_at_mut(count);
        rest.set(0, items.value(rt));
        for (index, slot) in slots.cells().iter().enumerate() {
            let item = tuple::item(items, index);
            let Some(converter) = super::getattr_opt(rt, item, "from_param")? else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("item {} in _argtypes_ has no from_param method", index + 1),
                ));
            };
            slot.set(converter);
        }
        tuple::from_slice(rt, &slots)
    })
}

fn funcptr_type_init(rt: &mut Rt, this: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ns = namespace(this).expect("class namespace");
    let info = init_info(rt, this)?;
    info.param.set(Param::FuncPtr);
    *info.format.borrow_mut() = Some("X{}".to_owned());
    info.flags.set(info.flags.get() | TYPEFLAG_ISPOINTER);
    info.align.set(fields::known("P").align());
    info.length.set(1);
    info.size.set(size_of::<usize>() as isize);
    info.accessor.set(None);
    // SAFETY: plain read of libffi's static pointer type.
    info.set_ffi(unsafe { *ffi::ptr_of(&ffi::ffi_type_pointer) });
    let key = super::name(rt, "_flags_")?;
    let flags = dict::lookup(rt, ns, key)?;
    let Some(flags) = flags.filter(|&flags| fields::is_int(rt, flags)) else {
        return Err(rt.raise(
            Exc::TypeError,
            "class must define _flags_ which must be an integer",
        ));
    };
    info.flags
        .set(fields::int_mask(flags) as i32 | TYPEFLAG_ISPOINTER);
    let key = super::name(rt, "_argtypes_")?;
    if let Some(argtypes) = dict::lookup(rt, ns, key)? {
        let converters = converters_from_argtypes(rt, argtypes)?;
        info.store(rt, &info.argtypes, argtypes);
        info.store(rt, &info.converters, converters);
    }
    let key = super::name(rt, "_restype_")?;
    if let Some(restype) = dict::lookup(rt, ns, key)? {
        if !restype.is_none() && from_type(restype).is_none() && !super::is_callable(rt, restype) {
            return Err(rt.raise(
                Exc::TypeError,
                "_restype_ must be a type, a callable, or None",
            ));
        }
        info.store(rt, &info.restype, restype);
        if let Some(checker) = super::getattr_opt(rt, restype, "_check_retval_")? {
            info.store(rt, &info.checker, checker);
        }
    }
    Ok(Value::NONE)
}

// ---------------------------------------------------------------------------------------
// Type creation

static STRUCT_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(cdata_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(struct_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        MethodDef::method(
            "__setattr__",
            NativeFn::Positional {
                min: 2,
                max: 2,
                f: struct_setattr,
            },
        )
        .with_doc("Implement setattr(self, name, value)."),
        MethodDef::method("__delattr__", NativeFn::OneArg(struct_delattr))
            .with_doc("Implement delattr(self, name)."),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

static UNION_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(cdata_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(union_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        MethodDef::method(
            "__setattr__",
            NativeFn::Positional {
                min: 2,
                max: 2,
                f: union_setattr,
            },
        )
        .with_doc("Implement setattr(self, name, value)."),
        MethodDef::method("__delattr__", NativeFn::OneArg(union_delattr))
            .with_doc("Implement delattr(self, name)."),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

static POINTER_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(pointer_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(pointer_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        MethodDef::method("set_type", NativeFn::OneArg(pointer_set_type))
            .with_doc("set_type($self, type, /)\n--\n\n"),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

static ARRAY_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(cdata_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(array_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

static SIMPLE_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(simple_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(simple_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

static FUNCPTR_METHODS: &[MethodDef] = &{
    let shared = cdatatype_methods!(cdata_from_param);
    [
        MethodDef::method("__init__", NativeFn::Keywords(funcptr_type_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
        shared[0],
        shared[1],
        shared[2],
        shared[3],
        shared[4],
    ]
};

/// Creates the metaclasses and the hidden `StgInfo` holder type.
pub fn init_types(vm: &mut VmThread) -> PyResult<()> {
    let holder = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "StgInfo",
            module: "_ctypes",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&super::STGINFO, holder);
    let type_type = vm.rt.ty(BuiltinType::Type);
    let layout = type_type.layout.get();
    let ctype = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "CType_Type",
            module: "_ctypes",
            doc: None,
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: CTYPE_METHODS,
        },
        &[type_type],
    )?;
    vm.register_type(&CTYPE_TYPE, ctype);
    for (key, name, doc, methods) in [
        (
            &STRUCT_TYPE,
            "PyCStructType",
            "metatype for the CData Objects",
            STRUCT_METHODS,
        ),
        (
            &UNION_TYPE,
            "UnionType",
            "metatype for the Union Objects",
            UNION_METHODS,
        ),
        (
            &POINTER_TYPE,
            "PyCPointerType",
            "metatype for the Pointer Objects",
            POINTER_METHODS,
        ),
        (
            &ARRAY_TYPE,
            "PyCArrayType",
            "metatype for the Array Objects",
            ARRAY_METHODS,
        ),
        (
            &SIMPLE_TYPE,
            "PyCSimpleType",
            "metatype for the PyCSimpleType Objects",
            SIMPLE_METHODS,
        ),
        (
            &FUNCPTR_TYPE,
            "PyCFuncPtrType",
            "metatype for C function pointers",
            FUNCPTR_METHODS,
        ),
    ] {
        let meta = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "_ctypes",
                doc: Some(doc),
                layout,
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[ctype],
        )?;
        vm.register_type(key, meta);
    }
    Ok(())
}
