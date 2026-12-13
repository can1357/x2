//! The buffer protocol (`pybuffer.h`): C consumers of x2 exporters, x2 consumers of C
//! exporters, and the `PyBuffer_*` helpers.
//!
//! A C consumer of an x2 object gets its `Py_buffer` from an export acquired with the
//! consumer's flags (`objects::buffer::HeldExport`): the export count stays raised and its
//! roots are reported to every collection ([`HeldViews`]) until `PyBuffer_Release`, from any
//! thread holding the GIL, in any order. An x2 consumer of a C exporter goes through
//! [`C_BUFFER_PROCS`], whose export lease queues the C release for the next safe point.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr::{self, null_mut};
use std::ffi::CString;
use std::rc::Rc;

use abi::Value;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs};
use objects::bytes::{self, ByteArray, Bytes};
use objects::{BuiltinType, CObject, Exc, Gc, PyResult, Rt, mro, string};

use crate::CallScope;
use crate::ffi::buffer::{
    Py_buffer, PyBUF_FORMAT, PyBUF_ND, PyBUF_READ, PyBUF_SIMPLE, PyBUF_STRIDES, PyBUF_WRITABLE,
    PyBUF_WRITE, getbufferproc, releasebufferproc,
};
use crate::ffi::{Py_ssize_t, PyObject, PyTypeObject};
use crate::mirror::{self, ret_int};
use crate::refcnt;
use crate::unicode::{c_bytes, method};

/// x2's view of C exporters: a `BufferProcs` that calls the C `bf_getbuffer`.
pub(crate) static C_BUFFER_PROCS: BufferProcs = BufferProcs::new(c_export);

/// True when `value` supports the buffer protocol (a native provider or `__buffer__`).
pub(crate) fn has_buffer(rt: &mut Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    if ty.buffer_ops().is_some() {
        return true;
    }
    let Ok(name) = objects::intern::intern_static(rt, "__buffer__") else {
        rt.clear_exception();
        return false;
    };
    let name = Gc::<string::Str>::downcast(name).expect("interned str");
    mro::lookup(ty, name).is_some()
}

/// The C `bf_getbuffer` of `tp` or its nearest C base (skipping the reverse slots that lead
/// back into x2).
unsafe fn c_getbuffer(mut tp: *mut PyTypeObject) -> getbufferproc {
    while !tp.is_null() {
        // SAFETY: valid type objects along the base chain.
        unsafe {
            let procs = (*tp).tp_as_buffer;
            if !procs.is_null()
                && let Some(get) = (*procs).bf_getbuffer
                && !crate::types::slots_rev::is_reverse_getbuffer(Some(get))
            {
                return Some(get);
            }
            tp = (*tp).tp_base;
        }
    }
    None
}

/// The C `bf_releasebuffer` matching [`c_getbuffer`].
unsafe fn c_releasebuffer(mut tp: *mut PyTypeObject) -> releasebufferproc {
    while !tp.is_null() {
        // SAFETY: valid type objects along the base chain.
        unsafe {
            let procs = (*tp).tp_as_buffer;
            if !procs.is_null()
                && let Some(get) = (*procs).bf_getbuffer
                && !crate::types::slots_rev::is_reverse_getbuffer(Some(get))
            {
                let release = (*procs).bf_releasebuffer;
                if release
                    .is_some_and(|f| crate::types::slots_rev::is_reverse_releasebuffer(Some(f)))
                {
                    return None;
                }
                return release;
            }
            tp = (*tp).tp_base;
        }
    }
    None
}

/// The C exporter of `op` when its x2 value is an extension instance with a C buffer slot.
unsafe fn c_exporter(op: *mut PyObject, value: Value) -> getbufferproc {
    Gc::<CObject>::downcast(value)?;
    // SAFETY: valid object (caller contract).
    unsafe { c_getbuffer((*op).ob_type) }
}

/// An all-zero `Py_buffer`.
const fn empty_view() -> Py_buffer {
    Py_buffer {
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
    }
}

/// The lease of a C export: releasing it queues the `Py_buffer` for `drain_releases`.
struct CLease(*mut Py_buffer);

// SAFETY: the lease holds only a Box-allocated `Py_buffer` (no GC values) and its drop only
// moves that pointer onto the C API's release queue: no C code, no Python, no exporter access.
unsafe impl BufferLease for CLease {}

impl Drop for CLease {
    fn drop(&mut self) {
        if crate::is_initialized() {
            // SAFETY: the state exists while the C API is initialized; only a Vec push.
            unsafe { crate::state() }
                .buffer_releases
                .push(self.0.cast());
        }
    }
}

/// C-contiguous strides of `shape` for elements of `itemsize` bytes.
fn c_strides(shape: &[usize], itemsize: usize) -> Vec<isize> {
    let mut strides = vec![0; shape.len()];
    let mut step = itemsize as isize;
    for index in (0..shape.len()).rev() {
        strides[index] = step;
        step = step.saturating_mul(shape[index] as isize);
    }
    strides
}

/// `BufferProcs::get` of C exporters: calls the C `bf_getbuffer` and wraps the view.
unsafe fn c_export(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<BufferExport> {
    // SAFETY: after init (the procs are installed on C types only).
    let op = unsafe { mirror::try_new_ref(rt, value) }?;
    // SAFETY: valid object.
    let Some(get) = (unsafe { c_getbuffer((*op).ob_type) }) else {
        // SAFETY: our reference.
        unsafe { refcnt::decref(op) };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "a bytes-like object is required, not '{}'",
                rt.type_name(value)
            ),
        ));
    };
    let view = Box::into_raw(Box::new(empty_view()));
    let status = {
        let _scope = CallScope::enter(rt);
        // SAFETY: a C buffer slot called with its object and a zeroed view.
        unsafe { get(op, view, flags.bits() as c_int) }
    };
    // SAFETY: our reference (the view holds its own).
    unsafe { refcnt::decref(op) };
    if status < 0 {
        // SAFETY: the view was never filled; it is ours.
        drop(unsafe { Box::from_raw(view) });
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::SystemError, "error return without exception set"));
    }
    // SAFETY: the C exporter filled the view.
    let filled = unsafe { &*view };
    let itemsize = filled.itemsize.max(1) as usize;
    let length = filled.len.max(0) as usize;
    let format = if filled.format.is_null() {
        "B".to_owned()
    } else {
        // SAFETY: a NUL-terminated format string (buffer protocol contract).
        unsafe { CStr::from_ptr(filled.format) }
            .to_string_lossy()
            .into_owned()
    };
    let ndim = filled.ndim.max(0) as usize;
    let shape: Vec<usize> = if filled.shape.is_null() {
        if ndim == 0 && !filled.format.is_null() {
            Vec::new()
        } else {
            vec![length / itemsize]
        }
    } else {
        // SAFETY: `ndim` dimensions (buffer protocol contract).
        unsafe { core::slice::from_raw_parts(filled.shape, ndim) }
            .iter()
            .map(|&extent| extent.max(0) as usize)
            .collect()
    };
    let strides = if filled.strides.is_null() {
        c_strides(&shape, itemsize)
    } else {
        // SAFETY: `ndim` strides (buffer protocol contract).
        unsafe { core::slice::from_raw_parts(filled.strides, ndim) }.to_vec()
    };
    let access = if filled.readonly != 0 {
        BufferAccess::ReadOnly
    } else {
        BufferAccess::Writable
    };
    let lease: Rc<dyn BufferLease> = Rc::new(CLease(view));
    // SAFETY: the C exporter keeps its storage valid until the view is released, which the
    // lease defers until the export ends; the exporter is held by `view.obj`.
    Ok(unsafe {
        BufferExport::new(
            filled.buf.cast(),
            length,
            &format,
            itemsize,
            shape,
            strides,
            access,
            Some(lease),
        )
    })
}

/// Runs the C releases of ended C buffer exports (`bf_releasebuffer`, then the view's
/// reference to its exporter).
///
/// # Safety
/// After `crate::init`, at a safe point (no borrowed x2 storage in use).
pub(crate) unsafe fn drain_releases(rt: &mut Rt) {
    loop {
        // SAFETY: after init.
        let pending = core::mem::take(&mut unsafe { crate::state() }.buffer_releases);
        if pending.is_empty() {
            return;
        }
        for raw in pending {
            // SAFETY: queued by `CLease::drop`, owned by the queue.
            let mut view = unsafe { Box::from_raw(raw.cast::<Py_buffer>()) };
            let obj = view.obj;
            if obj.is_null() {
                continue;
            }
            // SAFETY: the view's exporter reference keeps `obj` valid.
            if let Some(release) = unsafe { c_releasebuffer((*obj).ob_type) } {
                let _scope = CallScope::enter(rt);
                // SAFETY: the C release slot with the view its getbuffer filled.
                unsafe { release(obj, &raw mut *view) };
            }
            view.obj = null_mut();
            // SAFETY: the view's reference.
            unsafe { refcnt::decref(obj) };
        }
    }
}

/// The low bit of a view's `internal` when it holds an owner's export counter
/// (`objects::buffer::ExportCounter`, at least word-aligned) instead of a [`Hold`].
const EXPORT_TAG: usize = 1;

/// Bytes of a format string kept inside its [`Hold`] (NUL included).
const FORMAT_INLINE: usize = 16;

/// Most recycled [`Hold`] slots kept ([`HoldCache`]).
const HOLD_CACHE: usize = 64;

/// What a `Py_buffer` filled from an x2 exporter owns (its `internal`): the held export, whose
/// shape and strides the view points into, and the export's format as a C string. Listed in
/// [`HeldViews`] while held.
pub(crate) struct Hold {
    export: buffer::HeldExport,
    /// The NUL-terminated format when it fits (the common one- or two-character codes).
    format: [u8; FORMAT_INLINE],
    /// The format when it does not fit inline.
    long_format: Option<CString>,
    /// Its index in [`HeldViews`].
    index: usize,
    /// The bytes it owns outside the heap, counted as external heap memory while held.
    bytes: usize,
}

impl Hold {
    /// Builds the hold of `export` in `slot`, with its format as a C string (`B` for a format
    /// holding a NUL). Field by field: the export is large, and a hold built elsewhere would
    /// be copied in once more.
    fn init(slot: &mut MaybeUninit<Self>, export: buffer::HeldExport) -> &mut Self {
        let hold = slot.as_mut_ptr();
        // SAFETY: every field is written before the reference is made; `export` is read only
        // after it is in place.
        unsafe {
            (&raw mut (*hold).export).write(export);
            let text = (*hold).export.parts().format.as_bytes();
            let mut format = [0; FORMAT_INLINE];
            let long_format = if text.len() < FORMAT_INLINE && !text.contains(&0) {
                format[..text.len()].copy_from_slice(text);
                None
            } else {
                Some(CString::new(text).unwrap_or_else(|_| CString::from(c"B")))
            };
            let bytes = size_of::<Self>()
                + (*hold).export.external_bytes()
                + long_format
                    .as_ref()
                    .map_or(0, |text| text.as_bytes_with_nul().len());
            (&raw mut (*hold).format).write(format);
            (&raw mut (*hold).long_format).write(long_format);
            (&raw mut (*hold).index).write(0);
            (&raw mut (*hold).bytes).write(bytes);
            &mut *hold
        }
    }

    /// The format as a C string.
    fn format(&self) -> *const c_char {
        self.long_format
            .as_deref()
            .map_or_else(|| self.format.as_ptr().cast(), CStr::as_ptr)
    }
}

/// Allocations of released [`Hold`]s kept for the next views (`CapiState::hold_cache`), so a
/// `PyObject_GetBuffer`/`PyBuffer_Release` pair allocates nothing on the C API's side.
#[derive(Default)]
#[expect(
    clippy::vec_box,
    reason = "each allocation is handed out by pointer and must not move with the vector"
)]
pub(crate) struct HoldCache(Vec<Box<MaybeUninit<Hold>>>);

impl HoldCache {
    /// A recycled (or new) allocation for a hold.
    fn slot(&mut self) -> Box<MaybeUninit<Hold>> {
        self.0
            .pop()
            .unwrap_or_else(|| Box::new(MaybeUninit::uninit()))
    }

    /// Keeps an allocation for the next hold.
    fn recycle(&mut self, slot: Box<MaybeUninit<Hold>>) {
        if self.0.len() < HOLD_CACHE {
            self.0.push(slot);
        }
    }

    /// Moves the hold out of an allocation from [`Self::slot`], written and leaked by
    /// `fill_from_value`, and keeps the allocation.
    ///
    /// # Safety
    /// `hold` is such an allocation's initialised hold and is not used after.
    unsafe fn take(&mut self, hold: ptr::NonNull<Hold>) -> Hold {
        // SAFETY: a placed, initialised hold (caller contract), read once.
        let value = unsafe { hold.as_ptr().read() };
        // SAFETY: `place` made this pointer with `Box::into_raw`; its contents were moved out
        // above.
        let slot = unsafe { Box::from_raw(hold.as_ptr().cast::<MaybeUninit<Hold>>()) };
        self.recycle(slot);
        value
    }
}

/// The holds of the C buffer views filled from x2 exporters and not released yet
/// (`CapiState::held_views`, per interpreter). Every collection keeps their exports' roots
/// alive, whichever thread filled them; a view is released in any order (swap removal).
#[derive(Default)]
pub(crate) struct HeldViews(Vec<ptr::NonNull<Hold>>);

impl HeldViews {
    /// Reports the roots of every held export.
    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
        for hold in &self.0 {
            // SAFETY: listed holds are live: a hold leaves the list before it is freed.
            roots.values(unsafe { hold.as_ref() }.export.roots());
        }
    }

    /// Lists `hold`.
    fn push(&mut self, mut hold: ptr::NonNull<Hold>) {
        // SAFETY: a live hold the caller owns.
        unsafe { hold.as_mut().index = self.0.len() };
        self.0.push(hold);
    }

    /// Unlists `hold` (listed).
    fn remove(&mut self, hold: ptr::NonNull<Hold>) {
        // SAFETY: a listed hold is live.
        let index = unsafe { hold.as_ref().index };
        self.0.swap_remove(index);
        if let Some(mut moved) = self.0.get(index).copied() {
            // SAFETY: as above.
            unsafe { moved.as_mut().index = index };
        }
    }
}

/// Fills `view` from the x2 exporter `value` with the consumer's `flags`; 0 or -1.
///
/// # Safety
/// After `crate::init`; `view` is valid for writes.
pub(crate) unsafe fn fill_from_value(
    rt: &mut Rt,
    value: Value,
    view: *mut Py_buffer,
    flags: c_int,
) -> c_int {
    let result = (|| {
        // SAFETY: after init, on the interpreter thread.
        let mut slot = unsafe { crate::state() }.hold_cache.slot();
        let requested = BufferFlags::from_bits(flags as u32);
        let export = match buffer::HeldExport::acquire(rt, value, requested) {
            Ok(export) => export,
            Err(raised) => {
                // SAFETY: as above.
                unsafe { crate::state() }.hold_cache.recycle(slot);
                return Err(raised);
            }
        };
        let bytes = Hold::init(&mut slot, export).bytes;
        // Leaked here (built in place: the export is large); `end_hold` takes it back.
        let hold = ptr::NonNull::from(Box::leak(slot)).cast::<Hold>();
        // SAFETY: as above.
        let state = unsafe { crate::state() };
        // Rooted from here on, before anything can collect.
        state.held_views.push(hold);
        rt.heap_mut().note_external_alloc(bytes);
        // SAFETY: after init.
        let obj = match unsafe { mirror::try_new_ref(rt, value) } {
            Ok(obj) => obj,
            Err(raised) => {
                // SAFETY: the hold made above, listed and not handed out.
                unsafe { end_hold(rt, hold) };
                return Err(raised);
            }
        };
        // SAFETY: the hold is live until `release_view` and stays at its address, so the
        // view's shape and strides may point into its export.
        let held = unsafe { hold.as_ref() };
        let parts = held.export.parts();
        // SAFETY: `view` is valid for writes (caller contract); the hold outlives it until
        // `release_view`.
        unsafe {
            view.write(Py_buffer {
                buf: parts.buf.cast(),
                obj,
                len: parts.len as Py_ssize_t,
                itemsize: parts.itemsize as Py_ssize_t,
                readonly: c_int::from(parts.readonly),
                ndim: parts.shape.len() as c_int,
                format: if flags & PyBUF_FORMAT != 0 {
                    held.format().cast_mut()
                } else {
                    null_mut()
                },
                // Extents fit `Py_ssize_t`; C consumers only read the layout arrays.
                shape: if flags & PyBUF_ND != 0 {
                    parts.shape.as_ptr().cast::<Py_ssize_t>().cast_mut()
                } else {
                    null_mut()
                },
                strides: if flags & PyBUF_STRIDES == PyBUF_STRIDES {
                    parts.strides.as_ptr().cast_mut()
                } else {
                    null_mut()
                },
                suboffsets: null_mut(),
                internal: hold.as_ptr().cast(),
            });
        }
        Ok(())
    })();
    ret_int(result)
}

/// Unlists and frees `hold`, ending its export (a Python exporter's `__release_buffer__`
/// error is cleared, as `PyBuffer_Release` cannot report it).
///
/// # Safety
/// After `crate::init`; `hold` is a listed hold made by [`fill_from_value`], not used after.
unsafe fn end_hold(rt: &mut Rt, hold: ptr::NonNull<Hold>) {
    // SAFETY: after init, on the interpreter thread.
    let state = unsafe { crate::state() };
    state.held_views.remove(hold);
    // SAFETY: placed by `fill_from_value`, unlisted above and not used after.
    let hold = unsafe { state.hold_cache.take(hold) };
    rt.heap_mut().note_external_free(hold.bytes);
    let had_exception = rt.is_pending();
    hold.export.release(rt);
    if rt.is_pending() && !had_exception {
        rt.clear_exception();
    }
}

/// Releases an x2 `Py_buffer`, including a directly counted export.
///
/// # Safety
/// After `crate::init`; `view` was filled by an x2 exporter and not released yet.
pub(crate) unsafe fn release_view(rt: &mut Rt, view: *mut Py_buffer) {
    // SAFETY: caller contract.
    unsafe {
        let obj = (*view).obj;
        let internal = (*view).internal;
        (*view).obj = null_mut();
        (*view).internal = null_mut();
        if internal.addr() & EXPORT_TAG != 0 {
            // A directly counted export (`PyObject_GetBuffer`): its owner is alive until
            // `obj`'s reference goes below.
            let counter = internal.map_addr(|a| a & !EXPORT_TAG);
            (*counter.cast::<buffer::ExportCounter>()).leave();
        } else if let Some(hold) = ptr::NonNull::new(internal.cast::<Hold>()) {
            end_hold(rt, hold);
        }
        if !obj.is_null() {
            refcnt::decref(obj);
        }
    }
}

/// True when a memoryview's layout is at most one-dimensional and C-contiguous, so a
/// `PyBUF_SIMPLE` view of it is its bytes in order (else the generic export decides).
const fn simple_contiguous(parts: &buffer::RawParts<'_>) -> bool {
    match (parts.shape, parts.strides) {
        ([], _) => true,
        ([count], [stride]) => *count <= 1 || *stride == parts.itemsize as isize,
        _ => false,
    }
}

/// `PyObject_CheckBuffer`: 1 when `obj` supports the buffer protocol.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CheckBuffer(obj: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (C contract).
    if let Ok(value) = unsafe { mirror::value(rt, obj) } {
        // SAFETY: valid object.
        if unsafe { c_exporter(obj, value) }.is_some() {
            return 1;
        }
        c_int::from(has_buffer(rt, value))
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyObject_GetBuffer`: fills `view` from `obj` with the request `flags`; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetBuffer(
    obj: *mut PyObject,
    view: *mut Py_buffer,
    flags: c_int,
) -> c_int {
    // Fast path for exact bound `bytes` mirrors: no `rt()`, no `c_exporter`, no hold.
    if !obj.is_null()
        // SAFETY: valid object (C contract).
        && unsafe { (*obj).ob_type } == crate::types::builtin::static_type(BuiltinType::Bytes)
        // SAFETY: as above.
        && unsafe { mirror::has_head(obj) }
    {
        // SAFETY: headed object.
        let head = unsafe { mirror::head(obj) };
        // SAFETY: head is valid.
        let (tag, kind, flags_head, value) =
            unsafe { ((*head).tag, (*head).kind, (*head).flags, (*head).value) };
        if tag == mirror::HEAD_TAG_OBJECT
            && kind == mirror::MirrorKind::Bytes
            && flags_head & mirror::MirrorFlags::BOUND != 0
            && let Some(data) = Gc::<Bytes>::downcast(value)
        {
            let len = bytes::as_bytes(&data).len() as Py_ssize_t;
            // SAFETY: valid view and object (C contract); the data lives as long as `value`.
            return unsafe {
                PyBuffer_FillInfo(view, obj, bytes::data_ptr(data).cast(), len, 1, flags)
            };
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (C contract).
    let Ok(value) = (unsafe { mirror::value(rt, obj) }) else {
        return -1;
    };
    // SAFETY: valid object.
    if let Some(get) = unsafe { c_exporter(obj, value) } {
        let _scope = CallScope::enter(rt);
        // SAFETY: the exporter's C slot with its object and the caller's view.
        return unsafe { get(obj, view, flags) };
    }
    if rt.is_exact(value, BuiltinType::Bytes)
        && let Some(data) = Gc::<Bytes>::downcast(value)
    {
        // CPython's `bytes_getbuffer`: an immutable object exports its data with no export
        // count and no hold (`internal` stays null); the view's reference to `obj` keeps the
        // value, and so its data, alive (a counted C reference is a root).
        let len = bytes::as_bytes(&data).len() as Py_ssize_t;
        // SAFETY: valid view and object (C contract); the data lives as long as `value`.
        return unsafe {
            PyBuffer_FillInfo(view, obj, bytes::data_ptr(data).cast(), len, 1, flags)
        };
    }
    if rt.is_exact(value, BuiltinType::ByteArray)
        && let Some(array) = Gc::<ByteArray>::downcast(value)
    {
        // CPython's `bytearray_getbuffer`: the data with the export counted in the array (no
        // hold), so it refuses to resize until `PyBuffer_Release`.
        let len = bytes::len(value).unwrap_or(0) as Py_ssize_t;
        let data = bytes::array_data_ptr(array);
        let data = if data.is_null() {
            c"".as_ptr().cast_mut().cast::<c_void>()
        } else {
            data.cast::<c_void>()
        };
        // SAFETY: valid view and object (C contract); the data stays in place while the
        // export is counted.
        if unsafe { PyBuffer_FillInfo(view, obj, data, len, 0, flags) } != 0 {
            return -1;
        }
        let counter = bytes::bytearray_exports(array);
        // SAFETY: the array owns its counter while it lives, and the view's reference to
        // `obj` keeps it alive until `PyBuffer_Release` reads the tagged pointer back.
        unsafe {
            (*counter).enter();
            (*view).internal = counter
                .cast_mut()
                .cast::<c_void>()
                .map_addr(|a| a | EXPORT_TAG);
        }
        return 0;
    }
    if flags & !PyBUF_WRITABLE == 0
        && rt.is_exact(value, BuiltinType::MemoryView)
        && let Some(parts) = buffer::raw_parts(&value)
        && (flags & PyBUF_WRITABLE == 0 || !parts.readonly)
        && simple_contiguous(&parts)
        && let Some(counter) = buffer::memoryview_exports(&value)
    {
        // CPython's `memory_getbuf` for `PyBUF_SIMPLE`/`PyBUF_WRITABLE`: the view's own
        // buffer as bytes, its export counted in the memoryview (so `release()` refuses
        // while C holds it, and the exporter under it stays pinned by the view's export).
        // SAFETY: valid view and object (C contract); the memoryview, kept alive by the
        // view's reference to `obj`, owns its counter and keeps its data in place while the
        // export is counted.
        unsafe {
            refcnt::incref(obj);
            view.write(Py_buffer {
                buf: parts.buf.cast(),
                obj,
                len: parts.len as Py_ssize_t,
                itemsize: parts.itemsize as Py_ssize_t,
                readonly: c_int::from(parts.readonly),
                ndim: 1,
                format: null_mut(),
                shape: null_mut(),
                strides: null_mut(),
                suboffsets: null_mut(),
                internal: counter
                    .cast_mut()
                    .cast::<c_void>()
                    .map_addr(|a| a | EXPORT_TAG),
            });
            (*counter).enter();
        }
        return 0;
    }
    // SAFETY: `obj` keeps `value` rooted and nothing can resize the buffer between
    // obtaining its description and raising the count below.
    let contiguous =
        unsafe { buffer::counted_contiguous(rt, value, BufferFlags::from_bits(flags as u32)) };
    if let Some(parts) = contiguous {
        // SAFETY: valid view and object (C contract). The pointer to `itemsize` is into
        // the caller's view; the other pointers stay valid until its count is lowered.
        unsafe {
            refcnt::incref(obj);
            (*parts.counter).enter();
            view.write(Py_buffer {
                buf: parts.buf.cast(),
                obj,
                len: parts.len as Py_ssize_t,
                itemsize: parts.itemsize as Py_ssize_t,
                readonly: 0,
                ndim: 1,
                format: parts
                    .format
                    .map_or(null_mut(), |text| text.as_ptr().cast_mut()),
                shape: parts.shape,
                strides: if flags & PyBUF_STRIDES == PyBUF_STRIDES {
                    &raw mut (*view).itemsize
                } else {
                    null_mut()
                },
                suboffsets: null_mut(),
                internal: parts
                    .counter
                    .cast_mut()
                    .cast::<c_void>()
                    .map_addr(|a| a | EXPORT_TAG),
            });
        }
        return 0;
    }
    // SAFETY: valid view (C contract).
    unsafe { fill_from_value(rt, value, view, flags) }
}

/// `PyBuffer_Release`: releases a view obtained by `PyObject_GetBuffer` (NULL `obj`: no-op).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_Release(view: *mut Py_buffer) {
    // SAFETY: valid view (C contract).
    let obj = unsafe { (*view).obj };
    if obj.is_null() {
        return;
    }
    // Exact `bytes` exports hold no counter and no `Hold` (`internal` is null): release directly.
    // SAFETY: valid view and object (C contract).
    if unsafe {
        (*view).internal.is_null()
            && (*obj).ob_type == crate::types::builtin::static_type(BuiltinType::Bytes)
    } {
        // SAFETY: the view's reference.
        unsafe {
            (*view).obj = null_mut();
            refcnt::decref(obj);
        }
        return;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: the view's exporter is valid while the view holds it.
    let value = unsafe { mirror::value(rt, obj) };
    let Ok(value) = value else {
        rt.clear_exception();
        // SAFETY: the view's reference.
        unsafe {
            (*view).obj = null_mut();
            refcnt::decref(obj);
        }
        return;
    };
    // SAFETY: valid object.
    if unsafe { c_exporter(obj, value) }.is_some() {
        // SAFETY: valid object.
        if let Some(release) = unsafe { c_releasebuffer((*obj).ob_type) } {
            let _scope = CallScope::enter(rt);
            // SAFETY: the exporter's C release slot with its view.
            unsafe { release(obj, view) };
        }
        // SAFETY: the view's reference.
        unsafe {
            (*view).obj = null_mut();
            refcnt::decref(obj);
        }
        return;
    }
    // SAFETY: an x2 export, either directly counted or filled by `fill_from_value`.
    unsafe { release_view(rt, view) };
}

/// The dimensions of a view (empty for 0-d).
unsafe fn shape_of<'a>(view: *const Py_buffer) -> &'a [Py_ssize_t] {
    // SAFETY: valid view (caller contract).
    unsafe {
        let ndim = (*view).ndim.max(0) as usize;
        if (*view).shape.is_null() || ndim == 0 {
            &[]
        } else {
            core::slice::from_raw_parts((*view).shape, ndim)
        }
    }
}

/// CPython's `_IsCContiguous`.
unsafe fn is_c_contiguous(view: *const Py_buffer) -> bool {
    // SAFETY: valid view (caller contract).
    unsafe {
        if (*view).len == 0 || (*view).strides.is_null() {
            return true;
        }
        let shape = shape_of(view);
        let strides = core::slice::from_raw_parts((*view).strides, shape.len());
        let mut step = (*view).itemsize;
        for index in (0..shape.len()).rev() {
            if shape[index] > 1 && strides[index] != step {
                return false;
            }
            step *= shape[index];
        }
        true
    }
}

/// CPython's `_IsFortranContiguous`.
unsafe fn is_f_contiguous(view: *const Py_buffer) -> bool {
    // SAFETY: valid view (caller contract).
    unsafe {
        if (*view).len == 0 {
            return true;
        }
        let shape = shape_of(view);
        if (*view).strides.is_null() {
            if (*view).ndim <= 1 {
                return true;
            }
            return shape.iter().filter(|&&extent| extent > 1).count() <= 1;
        }
        let strides = core::slice::from_raw_parts((*view).strides, shape.len());
        let mut step = (*view).itemsize;
        for index in 0..shape.len() {
            if shape[index] > 1 && strides[index] != step {
                return false;
            }
            step *= shape[index];
        }
        true
    }
}

/// `PyBuffer_IsContiguous`: 1 when the view is contiguous in `order` (`C`, `F` or `A`).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_IsContiguous(view: *const Py_buffer, order: c_char) -> c_int {
    // SAFETY: valid view (C contract).
    unsafe {
        if !(*view).suboffsets.is_null() {
            return 0;
        }
        c_int::from(match order as u8 {
            b'C' => is_c_contiguous(view),
            b'F' => is_f_contiguous(view),
            b'A' => is_c_contiguous(view) || is_f_contiguous(view),
            _ => false,
        })
    }
}

/// `PyBuffer_GetPointer`: the address of the element at `indices`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_GetPointer(
    view: *const Py_buffer,
    indices: *const Py_ssize_t,
) -> *mut c_void {
    // SAFETY: valid view with `ndim` strides and indices (C contract).
    unsafe {
        let mut pointer = (*view).buf.cast::<u8>();
        for index in 0..(*view).ndim.max(0) as usize {
            pointer = pointer.offset(*(*view).strides.add(index) * *indices.add(index));
            if !(*view).suboffsets.is_null() && *(*view).suboffsets.add(index) >= 0 {
                pointer = (*pointer.cast::<*mut u8>()).offset(*(*view).suboffsets.add(index));
            }
        }
        pointer.cast()
    }
}

/// `PyBuffer_FillContiguousStrides`: contiguous strides of `shape` in `order`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_FillContiguousStrides(
    nd: c_int,
    shape: *mut Py_ssize_t,
    strides: *mut Py_ssize_t,
    itemsize: c_int,
    order: c_char,
) {
    let dims = nd.max(0) as usize;
    let mut step = itemsize as Py_ssize_t;
    // SAFETY: `nd` dimensions (C contract).
    unsafe {
        if order as u8 == b'F' {
            for index in 0..dims {
                *strides.add(index) = step;
                step *= *shape.add(index);
            }
        } else {
            for index in (0..dims).rev() {
                *strides.add(index) = step;
                step *= *shape.add(index);
            }
        }
    }
}

/// The byte offsets of every element of a strided view, in `order` (`F`: first index fastest).
unsafe fn element_offsets(view: *const Py_buffer, fortran: bool) -> Vec<isize> {
    // SAFETY: valid view (caller contract).
    unsafe {
        let shape = shape_of(view);
        if shape.is_empty() || (*view).strides.is_null() {
            let count = ((*view).len / (*view).itemsize.max(1)).max(0) as usize;
            let itemsize = (*view).itemsize.max(1);
            return (0..count as isize).map(|index| index * itemsize).collect();
        }
        let strides = core::slice::from_raw_parts((*view).strides, shape.len());
        let total: Py_ssize_t = shape.iter().product();
        let mut offsets = Vec::with_capacity(total.max(0) as usize);
        let mut index = vec![0_isize; shape.len()];
        for _ in 0..total.max(0) {
            offsets.push(index.iter().zip(strides).map(|(i, s)| i * s).sum());
            let order: Vec<usize> = if fortran {
                (0..shape.len()).collect()
            } else {
                (0..shape.len()).rev().collect()
            };
            for dim in order {
                index[dim] += 1;
                if index[dim] < shape[dim] {
                    break;
                }
                index[dim] = 0;
            }
        }
        offsets
    }
}

/// `PyBuffer_ToContiguous`: copies the view's elements into `buf` in `order`; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_ToContiguous(
    buf: *mut c_void,
    src: *const Py_buffer,
    len: Py_ssize_t,
    order: c_char,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid view and buffer (C contract).
    unsafe {
        if len != (*src).len {
            let _ = rt.raise(Exc::ValueError, "PyBuffer_ToContiguous: len != view->len");
            return -1;
        }
        if PyBuffer_IsContiguous(src, order) != 0 {
            ptr::copy(
                (*src).buf.cast::<u8>(),
                buf.cast::<u8>(),
                len.max(0) as usize,
            );
            return 0;
        }
        let itemsize = (*src).itemsize.max(1) as usize;
        let mut target = buf.cast::<u8>();
        for offset in element_offsets(src, order as u8 == b'F') {
            ptr::copy((*src).buf.cast::<u8>().offset(offset), target, itemsize);
            target = target.add(itemsize);
        }
    }
    0
}

/// `PyBuffer_FromContiguous`: copies `len` contiguous bytes into the view's elements; 0.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_FromContiguous(
    view: *const Py_buffer,
    buf: *const c_void,
    len: Py_ssize_t,
    fort: c_char,
) -> c_int {
    // SAFETY: valid view and buffer (C contract).
    unsafe {
        let len = len.min((*view).len).max(0) as usize;
        if PyBuffer_IsContiguous(view, fort) != 0 {
            ptr::copy(buf.cast::<u8>(), (*view).buf.cast::<u8>(), len);
            return 0;
        }
        let itemsize = (*view).itemsize.max(1) as usize;
        let mut source = buf.cast::<u8>();
        let mut copied = 0;
        for offset in element_offsets(view, fort as u8 == b'F') {
            if copied + itemsize > len {
                break;
            }
            ptr::copy(source, (*view).buf.cast::<u8>().offset(offset), itemsize);
            source = source.add(itemsize);
            copied += itemsize;
        }
    }
    0
}

/// `PyObject_CopyData`: copies the contents of `src` into the writable buffer of `dest`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CopyData(dest: *mut PyObject, src: *mut PyObject) -> c_int {
    // SAFETY: valid objects (C contract).
    let (dest_ok, src_ok) = unsafe { (PyObject_CheckBuffer(dest), PyObject_CheckBuffer(src)) };
    if dest_ok == 0 || src_ok == 0 {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(
            Exc::TypeError,
            "both destination and source must be bytes-like objects",
        );
        return -1;
    }
    let mut target = empty_view();
    // SAFETY: valid object and view.
    if unsafe { PyObject_GetBuffer(dest, &raw mut target, crate::ffi::buffer::PyBUF_FULL) } != 0 {
        return -1;
    }
    let mut source = empty_view();
    // SAFETY: valid object and view.
    if unsafe { PyObject_GetBuffer(src, &raw mut source, crate::ffi::buffer::PyBUF_FULL_RO) } != 0 {
        // SAFETY: the filled target view.
        unsafe { PyBuffer_Release(&raw mut target) };
        return -1;
    }
    let status = if target.len < source.len {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(
            Exc::BufferError,
            "destination is too small to receive data from source",
        );
        -1
    } else {
        let mut data = vec![0_u8; source.len.max(0) as usize];
        // SAFETY: filled views; `data` holds `source.len` bytes.
        unsafe {
            if PyBuffer_ToContiguous(
                data.as_mut_ptr().cast(),
                &raw const source,
                source.len,
                b'C' as c_char,
            ) < 0
            {
                -1
            } else {
                PyBuffer_FromContiguous(
                    &raw const target,
                    data.as_ptr().cast(),
                    source.len,
                    b'C' as c_char,
                )
            }
        }
    };
    // SAFETY: the filled views.
    unsafe {
        PyBuffer_Release(&raw mut source);
        PyBuffer_Release(&raw mut target);
    }
    status
}

/// `PyBuffer_FillInfo`: fills a one-dimensional unsigned-byte view of `len` bytes at `buf`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_FillInfo(
    view: *mut Py_buffer,
    obj: *mut PyObject,
    buf: *mut c_void,
    len: Py_ssize_t,
    readonly: c_int,
    flags: c_int,
) -> c_int {
    if view.is_null() {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(
            Exc::BufferError,
            "PyBuffer_FillInfo: view==NULL argument is obsolete",
        );
        return -1;
    }
    if flags == PyBUF_READ || flags == PyBUF_WRITE {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = crate::unicode::bad_internal(rt, "Objects/abstract.c", 785);
        return -1;
    }
    if flags & PyBUF_WRITABLE == PyBUF_WRITABLE && readonly == 1 {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(Exc::BufferError, "Object is not writable.");
        return -1;
    }
    if !obj.is_null() {
        // SAFETY: valid object (C contract).
        unsafe { refcnt::incref(obj) };
    }
    // SAFETY: valid view (C contract); shape/strides point into the view itself, as CPython.
    unsafe {
        (*view).obj = obj;
        (*view).buf = buf;
        (*view).len = len;
        (*view).readonly = readonly;
        (*view).itemsize = 1;
        (*view).format = if flags & PyBUF_FORMAT == PyBUF_FORMAT {
            c"B".as_ptr().cast_mut()
        } else {
            null_mut()
        };
        (*view).ndim = 1;
        (*view).shape = if flags & PyBUF_ND == PyBUF_ND {
            &raw mut (*view).len
        } else {
            null_mut()
        };
        (*view).strides = if flags & PyBUF_STRIDES == PyBUF_STRIDES {
            &raw mut (*view).itemsize
        } else {
            null_mut()
        };
        (*view).suboffsets = null_mut();
        (*view).internal = null_mut();
    }
    0
}

/// `PyBuffer_SizeFromFormat`: `struct.calcsize(format)`; -1 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_SizeFromFormat(format: *const c_char) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid C string (C contract).
        let text = crate::unicode::decode_utf8(rt, unsafe { c_bytes(format) })?;
        let module = crate::codecs::import(rt, "struct")?;
        let size = method(rt, module, "calcsize", &[text])?;
        crate::unicode::ssize_of(rt, size)
    })();
    crate::mirror::ret_ssize(result)
}

// ---------------------------------------------------------------------------------------------
// The old buffer API (`Objects/abstract.c`, removed from the 3.x API, kept in the stable ABI).

/// `PyObject_CheckReadBuffer`: 1 when `obj` exports a simple buffer (any export error is
/// cleared), else 0.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CheckReadBuffer(obj: *mut PyObject) -> c_int {
    // SAFETY: valid object (C contract).
    if unsafe { PyObject_CheckBuffer(obj) } == 0 {
        return 0;
    }
    let mut view = MaybeUninit::<Py_buffer>::zeroed();
    // SAFETY: valid object and a writable view.
    if unsafe { PyObject_GetBuffer(obj, view.as_mut_ptr(), PyBUF_SIMPLE) } == -1 {
        // SAFETY: exported-function contract.
        unsafe { crate::rt() }.clear_exception();
        return 0;
    }
    // SAFETY: the export acquired above.
    unsafe { PyBuffer_Release(view.as_mut_ptr()) };
    1
}

/// `as_read_buffer`: the address and length of `obj`'s simple buffer (released before
/// returning, as CPython); `SystemError` for a NULL argument.
unsafe fn as_read_buffer(
    obj: *mut PyObject,
    buffer: *mut *const c_void,
    buffer_len: *mut Py_ssize_t,
) -> c_int {
    if obj.is_null() || buffer.is_null() || buffer_len.is_null() {
        // SAFETY: exported-function contract.
        let _raised = crate::object::null_error(unsafe { crate::rt() });
        return -1;
    }
    let mut view = MaybeUninit::<Py_buffer>::zeroed();
    // SAFETY: valid object and a writable view.
    if unsafe { PyObject_GetBuffer(obj, view.as_mut_ptr(), PyBUF_SIMPLE) } != 0 {
        return -1;
    }
    // SAFETY: filled by a successful export; writable outputs (C contract).
    unsafe {
        *buffer = (*view.as_ptr()).buf.cast_const();
        *buffer_len = (*view.as_ptr()).len;
        PyBuffer_Release(view.as_mut_ptr());
    }
    0
}

/// `PyObject_AsCharBuffer`: the read-only address and length of `obj`'s simple buffer; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_AsCharBuffer(
    obj: *mut PyObject,
    buffer: *mut *const c_char,
    buffer_len: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwards the C contract.
    unsafe { as_read_buffer(obj, buffer.cast(), buffer_len) }
}

/// `PyObject_AsReadBuffer`: as `PyObject_AsCharBuffer` for arbitrary data.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_AsReadBuffer(
    obj: *mut PyObject,
    buffer: *mut *const c_void,
    buffer_len: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwards the C contract.
    unsafe { as_read_buffer(obj, buffer, buffer_len) }
}

/// `PyObject_AsWriteBuffer`: the writable address and length of `obj`'s buffer; -1 with
/// `TypeError("expected a writable bytes-like object")` when it has none.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_AsWriteBuffer(
    obj: *mut PyObject,
    buffer: *mut *mut c_void,
    buffer_len: *mut Py_ssize_t,
) -> c_int {
    if obj.is_null() || buffer.is_null() || buffer_len.is_null() {
        // SAFETY: exported-function contract.
        let _raised = crate::object::null_error(unsafe { crate::rt() });
        return -1;
    }
    let mut view = MaybeUninit::<Py_buffer>::zeroed();
    // SAFETY: valid object and a writable view.
    let exported = unsafe { PyObject_CheckBuffer(obj) } != 0
        // SAFETY: as above.
        && unsafe { PyObject_GetBuffer(obj, view.as_mut_ptr(), PyBUF_WRITABLE) } == 0;
    if !exported {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        rt.clear_exception();
        let _raised = rt.raise(Exc::TypeError, "expected a writable bytes-like object");
        return -1;
    }
    // SAFETY: filled by a successful export; writable outputs (C contract).
    unsafe {
        *buffer = (*view.as_ptr()).buf;
        *buffer_len = (*view.as_ptr()).len;
        PyBuffer_Release(view.as_mut_ptr());
    }
    0
}
