//! `memoryobject.h`: memoryviews of x2 and C exporters and of raw C memory.
//!
//! A memoryview crosses as a mirror of kind `MemoryView` whose `Py_buffer` (behind
//! `PyMemoryView_GET_BUFFER`) describes the view's export; the format, shape and strides it
//! points at are C copies owned by the mirror. Raw C memory (`PyMemoryView_FromMemory`,
//! `PyMemoryView_FromBuffer`) is exported by a private x2 type whose buffer provider describes
//! that memory, wrapped in a memoryview whose `obj` is `None`.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int};
use core::ptr::null_mut;
use std::ffi::CString;

use abi::Value;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{Exc, Gc, PyResult, Rt, Type, TypeFlags, attribute, intern, list};

use crate::ffi::buffer::{Py_buffer, PyBUF_WRITE};
use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject, PyVarObject};
use crate::mirror::{self, KindOps, MirrorKind, ret};
use crate::pins::PinKey;
use crate::unicode::method;

/// The private part of a memoryview mirror (`PyMemoryViewObject` of the patched header).
#[repr(C)]
struct MemoryViewMirror {
    ob_base: PyVarObject,
    copies: *mut Copies,
    hash: Py_hash_t,
    flags: c_int,
    exports: Py_ssize_t,
    view: Py_buffer,
    weakreflist: *mut PyObject,
    array: [Py_ssize_t; 1],
}

/// C copies of a view's format, shape and strides, owned by its mirror.
struct Copies {
    format: CString,
    shape: Vec<Py_ssize_t>,
    strides: Vec<Py_ssize_t>,
}

static MEMORYVIEW_OPS: KindOps = KindOps {
    size: |_, _| size_of::<MemoryViewMirror>(),
    init: memoryview_init,
    bind: None,
    refresh: None,
    clear: Some(memoryview_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the memoryview mirror kind and the raw memory exporter type.
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::MemoryView, &MEMORYVIEW_OPS) };
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "_x2_raw_memory",
            module: "builtins",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    ty.buffer.set(Some(&RAW_PROCS));
    let value = ty.value(rt);
    // SAFETY: after the state exists.
    unsafe { crate::add_root(value) };
    Ok(())
}

/// Fills the `Py_buffer` of a fresh memoryview mirror from the view's export.
unsafe fn memoryview_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let m = op.cast::<MemoryViewMirror>();
    let base = {
        let key = intern::intern_static(rt, "obj")?;
        match attribute::getattr(rt, value, key) {
            Ok(base) if !base.is_none() => Some(base),
            Ok(_) => None,
            Err(_) => {
                rt.clear_exception();
                None
            }
        }
    };
    let Some(parts) = buffer::raw_parts(&value) else {
        return Ok(());
    };
    let copies = Box::new(Copies {
        format: CString::new(parts.format).unwrap_or_else(|_| CString::from(c"B")),
        shape: parts
            .shape
            .iter()
            .map(|&extent| extent as Py_ssize_t)
            .collect(),
        strides: parts.strides.to_vec(),
    });
    let (buf, len, readonly, itemsize) = (parts.buf, parts.len, parts.readonly, parts.itemsize);
    let copies = Box::into_raw(copies);
    // SAFETY: a fresh mirror of this kind (KindOps contract); the copies live until `clear`.
    unsafe {
        (*m).copies = copies;
        (*m).hash = -1;
        (*m).view = Py_buffer {
            buf: buf.cast(),
            obj: null_mut(),
            len: len as Py_ssize_t,
            itemsize: itemsize as Py_ssize_t,
            readonly: c_int::from(readonly),
            ndim: (*copies).shape.len() as c_int,
            format: (*copies).format.as_ptr().cast_mut(),
            shape: (*copies).shape.as_mut_ptr(),
            strides: (*copies).strides.as_mut_ptr(),
            suboffsets: null_mut(),
            internal: null_mut(),
        };
        if let Some(base) = base {
            (*m).view.obj = mirror::borrow_in(rt, op, PinKey::Index(0), base);
            if (*m).view.obj.is_null() {
                rt.clear_exception();
            }
        }
    }
    Ok(())
}

/// Frees the C copies of a memoryview mirror.
unsafe fn memoryview_clear(_rt: &mut Rt, op: *mut PyObject) {
    let m = op.cast::<MemoryViewMirror>();
    // SAFETY: a memoryview mirror being released (KindOps contract).
    unsafe {
        let copies = (*m).copies;
        (*m).copies = null_mut();
        (*m).view = Py_buffer {
            buf: null_mut(),
            obj: null_mut(),
            len: 0,
            itemsize: 0,
            readonly: 0,
            ndim: 0,
            format: null_mut(),
            shape: null_mut(),
            strides: null_mut(),
            suboffsets: null_mut(),
            internal: null_mut(),
        };
        if !copies.is_null() {
            drop(Box::from_raw(copies));
        }
    }
}

/// `_PyX2_MemoryViewBuffer`: the `Py_buffer` of a memoryview mirror (NULL for anything else).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_MemoryViewBuffer(op: *mut PyObject) -> *mut Py_buffer {
    // SAFETY: valid object (C contract).
    unsafe {
        if mirror::has_head(op) && (*mirror::head(op)).kind == MirrorKind::MemoryView {
            &raw mut (*op.cast::<MemoryViewMirror>()).view
        } else {
            null_mut()
        }
    }
}

/// Raw C memory exported as a buffer.
struct RawMemory {
    data: Cell<*mut u8>,
    len: usize,
    readonly: bool,
    itemsize: usize,
    format: String,
    shape: Vec<usize>,
    strides: Vec<isize>,
    /// The storage when the memory is a private copy (`data` points into it); empty when C
    /// owns the memory.
    _owned: Vec<u8>,
}

// SAFETY: the payload holds no GC values; its drop frees only Rust-owned vectors.
unsafe impl NativeObject for RawMemory {}

static RAW_PROCS: BufferProcs = BufferProcs { get: raw_export };

/// `BufferProcs::get` of raw memory: describes the C memory as given.
unsafe fn raw_export(rt: &mut Rt, value: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let Some(raw) = native::get::<RawMemory>(&value) else {
        return Err(rt.raise(Exc::SystemError, "not a raw C memory exporter"));
    };
    let access = if raw.readonly {
        BufferAccess::ReadOnly
    } else {
        BufferAccess::Writable
    };
    // SAFETY: the C caller of `PyMemoryView_FromMemory`/`FromBuffer` keeps the memory valid
    // for the memoryview's lifetime (CPython's contract), and the description matches it.
    Ok(unsafe {
        BufferExport::new(
            raw.data.get(),
            raw.len,
            &raw.format,
            raw.itemsize,
            raw.shape.clone(),
            raw.strides.clone(),
            access,
            None,
        )
    })
}

/// A memoryview with `obj` None over raw C memory.
fn raw_memoryview(rt: &mut Rt, raw: RawMemory) -> PyResult<Value> {
    // SAFETY: after init; `init` rooted the raw memory type, found by its buffer provider.
    let found = unsafe { crate::state() }.roots.iter().find_map(|&root| {
        Gc::<Type>::downcast(root).filter(|ty| {
            ty.buffer
                .get()
                .is_some_and(|ops| core::ptr::addr_eq(ops, &raw const RAW_PROCS))
        })
    });
    let Some(ty) = found else {
        return Err(rt.raise(Exc::SystemError, "the raw memory type is not initialized"));
    };
    let exporter = native::alloc(rt, ty, raw)?;
    buffer::anonymous_memoryview(rt, exporter)
}

/// `PyMemoryView_FromObject`: `memoryview(obj)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMemoryView_FromObject(obj: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let value = unsafe { mirror::value(rt, obj) }?;
        buffer::memoryview(rt, value)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyMemoryView_FromMemory`: a one-dimensional unsigned-byte view of `size` bytes at `mem`,
/// writable for `PyBUF_WRITE` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMemoryView_FromMemory(
    mem: *mut c_char,
    size: Py_ssize_t,
    flags: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let size = size.max(0) as usize;
    let raw = RawMemory {
        data: Cell::new(mem.cast()),
        len: size,
        readonly: flags != PyBUF_WRITE,
        itemsize: 1,
        format: "B".to_owned(),
        shape: vec![size],
        strides: vec![1],
        _owned: Vec::new(),
    };
    let result = raw_memoryview(rt, raw);
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyMemoryView_FromBuffer`: a view described by `info` (its `obj` is ignored; new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMemoryView_FromBuffer(info: *const Py_buffer) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid view (C contract).
        let info = unsafe { &*info };
        if info.buf.is_null() {
            return Err(rt.raise(
                Exc::ValueError,
                "PyMemoryView_FromBuffer(): info->buf must not be NULL",
            ));
        }
        let itemsize = info.itemsize.max(1) as usize;
        let len = info.len.max(0) as usize;
        let format = if info.format.is_null() {
            "B".to_owned()
        } else {
            // SAFETY: a NUL-terminated format (buffer protocol contract).
            unsafe { CStr::from_ptr(info.format) }
                .to_string_lossy()
                .into_owned()
        };
        let ndim = info.ndim.max(0) as usize;
        let shape: Vec<usize> = if info.shape.is_null() {
            if ndim == 0 && !info.format.is_null() {
                Vec::new()
            } else {
                vec![len / itemsize]
            }
        } else {
            // SAFETY: `ndim` dimensions (buffer protocol contract).
            unsafe { core::slice::from_raw_parts(info.shape, ndim) }
                .iter()
                .map(|&extent| extent.max(0) as usize)
                .collect()
        };
        let strides = if info.strides.is_null() {
            let mut strides = vec![0; shape.len()];
            let mut step = itemsize as isize;
            for index in (0..shape.len()).rev() {
                strides[index] = step;
                step *= shape[index] as isize;
            }
            strides
        } else {
            // SAFETY: `ndim` strides (buffer protocol contract).
            unsafe { core::slice::from_raw_parts(info.strides, ndim) }.to_vec()
        };
        raw_memoryview(
            rt,
            RawMemory {
                data: Cell::new(info.buf.cast()),
                len,
                readonly: info.readonly != 0,
                itemsize,
                format,
                shape,
                strides,
                _owned: Vec::new(),
            },
        )
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// Whether a view's strides make it contiguous in `order` (`C`, `F`, or `A` for either).
fn contiguous(shape: &[usize], strides: &[isize], itemsize: usize, order: u8) -> bool {
    let check = |dims: &mut dyn Iterator<Item = usize>| {
        let mut step = itemsize as isize;
        for index in dims {
            if shape[index] > 1 && strides[index] != step {
                return false;
            }
            step *= shape[index] as isize;
        }
        true
    };
    let c = check(&mut (0..shape.len()).rev());
    let f = check(&mut (0..shape.len()));
    match order {
        b'C' => c,
        b'F' => f,
        b'A' => c || f,
        _ => false,
    }
}

/// `PyMemoryView_GetContiguous`: a contiguous view of `base` in `order` (`C`, `F` or `A`),
/// copying when needed for `PyBUF_READ` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMemoryView_GetContiguous(
    base: *mut PyObject,
    buffertype: c_int,
    order: c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let value = unsafe { mirror::value(rt, base) }?;
        let view = buffer::memoryview(rt, value)?;
        let Some(parts) = buffer::raw_parts(&view) else {
            return Err(rt.raise(Exc::SystemError, "the memoryview was released"));
        };
        let readonly = parts.readonly;
        let is_contiguous = contiguous(parts.shape, parts.strides, parts.itemsize, order as u8);
        let format = parts.format.to_owned();
        let shape = parts.shape.to_vec();
        let itemsize = parts.itemsize;
        if buffertype == PyBUF_WRITE && readonly {
            return Err(rt.raise(Exc::BufferError, "underlying buffer is not writable"));
        }
        if is_contiguous {
            return Ok(view);
        }
        if buffertype == PyBUF_WRITE {
            return Err(rt.raise(
                Exc::BufferError,
                "writable contiguous buffer requested for a non-contiguous object.",
            ));
        }
        if order as u8 == b'F' && shape.len() > 1 {
            // A Fortran-ordered copy with Fortran strides, as CPython's
            // `memory_from_contiguous_copy`.
            let order_value = intern::intern_static(rt, "F")?;
            let data = method(rt, view, "tobytes", &[order_value])?;
            let mut owned = buffer::to_vec(rt, data)?;
            let mut strides = Vec::with_capacity(shape.len());
            let mut step = itemsize as isize;
            for &extent in &shape {
                strides.push(step);
                step *= extent as isize;
            }
            return raw_memoryview(
                rt,
                RawMemory {
                    data: Cell::new(owned.as_mut_ptr()),
                    len: owned.len(),
                    readonly: true,
                    itemsize,
                    format,
                    shape,
                    strides,
                    _owned: owned,
                },
            );
        }
        let order_value = intern::intern_static(rt, "C")?;
        let data = method(rt, view, "tobytes", &[order_value])?;
        let copy = buffer::memoryview(rt, data)?;
        if format == "B" && shape.len() == 1 {
            return Ok(copy);
        }
        let format = objects::string::from_str(rt, &format)?;
        let mut extents = Vec::with_capacity(shape.len());
        for extent in shape {
            extents.push(objects::int::from_i64(rt, extent as i64)?);
        }
        let shape = list::from_slice(rt, &extents)?;
        method(rt, copy, "cast", &[format, shape])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}
