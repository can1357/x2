//! C-callable thunks for Python callables (`callbacks.c`): a libffi closure whose user data
//! is the thunk object, which converts the C arguments, calls the Python callable and
//! stores its result for C. Errors cannot propagate into C: they are reported as
//! unraisable, as CPython does.

use core::cell::Cell;
use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};

use abi::{GcHeader, Value, rooted};
use objects::layout::object_of;
use objects::typeops::{self, StaticTypeSpec};
use objects::{Exc, Gc, PyResult, Rt, TypeFlags, call as pycall, native, tuple};
use vm::{VmThread, gil};

use super::ffi::{self, FfiCif, FfiClosure, FfiType};
use super::fields::{self, Accessor, Kind};
use super::{FUNCFLAG_USE_ERRNO, THUNK, cdata, registered, stginfo};

/// A C-callable wrapper of a Python callable (`CThunkObject`).
pub struct Thunk {
    owner: Cell<Option<NonNull<GcHeader>>>,
    closure: *mut FfiClosure,
    code: *mut c_void,
    _cif: Box<FfiCif>,
    atypes: Box<[*mut FfiType]>,
    restype_ffi: *mut FfiType,
    setfunc: Option<Accessor>,
    flags: i32,
    converters: Cell<Value>,
    callable: Cell<Value>,
    restype: Cell<Value>,
}

impl Thunk {
    fn store(&self, rt: &Rt, cell: &Cell<Value>, value: Value) {
        if let Some(owner) = self.owner.get() {
            rt.barrier_object(owner);
        }
        cell.set(value);
    }
}

impl Drop for Thunk {
    fn drop(&mut self) {
        if !self.closure.is_null() {
            // SAFETY: the closure came from `ffi_closure_alloc` and is freed exactly once.
            unsafe { ffi::ffi_closure_free(self.closure) };
        }
    }
}

// SAFETY: the Python references are in traced cells; destruction frees only the closure,
// the interface and the type array, all owned.
unsafe impl native::NativeObject for Thunk {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.converters.get());
        tracer.value(self.callable.get());
        tracer.value(self.restype.get());
    }

    fn external_bytes(&self) -> usize {
        ffi::CLOSURE_SIZE + size_of::<FfiCif>() + self.atypes.len() * size_of::<usize>()
    }
}

/// The executable address of the thunk `thunk`.
pub fn code_address(thunk: Value) -> *mut u8 {
    native::get::<Thunk>(&thunk).expect("thunk").code.cast()
}

/// The libffi type of an argument type (`_ctypes_get_ffi_type`).
fn argument_ffi(class: Value) -> *mut FfiType {
    stginfo::from_type(class)
        .map_or_else(|| ffi::ptr_of(&ffi::ffi_type_sint32), stginfo::StgInfo::ffi)
}

/// A thunk calling `callable` with arguments of the types in the tuple `converters`,
/// returning `restype` (`_ctypes_alloc_callback`).
pub fn alloc(
    rt: &mut Rt,
    callable: Value,
    converters: Value,
    restype: Value,
    flags: i32,
) -> PyResult<Value> {
    // A call of the thunk takes the GIL through the C API (`closure_entry`).
    super::ensure_capi(rt)?;
    let types = Gc::<tuple::Tuple>::downcast(converters).expect("argument type tuple");
    let count = tuple::len(types);
    let mut atypes: Vec<*mut FfiType> = (0..count)
        .map(|index| argument_ffi(tuple::item(types, index)))
        .collect();
    atypes.push(ptr::null_mut());
    let mut atypes = atypes.into_boxed_slice();
    let (setfunc, restype_ffi) = if restype.is_none() {
        (None, ffi::ptr_of(&ffi::ffi_type_void))
    } else {
        let accessor = stginfo::from_type(restype)
            .and_then(|info| info.accessor.get().map(|accessor| (accessor, info.ffi())));
        let Some((accessor, restype_ffi)) = accessor else {
            return Err(rt.raise(Exc::TypeError, "invalid result type for callback function"));
        };
        (Some(accessor), restype_ffi)
    };
    let mut code = ptr::null_mut();
    // SAFETY: a valid out-pointer for the executable address.
    let closure = unsafe { ffi::ffi_closure_alloc(ffi::CLOSURE_SIZE, &raw mut code) };
    if closure.is_null() {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    let mut cif = Box::new(FfiCif::new());
    // The interface's heap address stays put when the box moves into the thunk.
    let cif_pointer: *mut FfiCif = &raw mut *cif;
    // SAFETY: the types describe `count` arguments and stay alive with the thunk.
    let status = unsafe {
        ffi::ffi_prep_cif(
            cif_pointer,
            ffi::DEFAULT_ABI,
            count as u32,
            restype_ffi,
            atypes.as_mut_ptr(),
        )
    };
    let thunk = Thunk {
        owner: Cell::new(None),
        closure,
        code,
        _cif: cif,
        atypes,
        restype_ffi,
        setfunc,
        flags,
        converters: Cell::new(Value::NONE),
        callable: Cell::new(Value::NONE),
        restype: Cell::new(Value::NONE),
    };
    if status != ffi::OK {
        drop(thunk);
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("ffi_prep_cif failed with {status}"),
        ));
    }
    let class = registered(rt, &THUNK);
    let object = native::alloc(rt, class, thunk)?;
    let thunk = native::get::<Thunk>(&object).expect("fresh thunk");
    thunk.owner.set(object_of(object));
    thunk.store(rt, &thunk.converters, converters);
    thunk.store(rt, &thunk.callable, callable);
    thunk.store(rt, &thunk.restype, restype);
    // SAFETY: the closure, interface and user data (the thunk, which never moves) all live as
    // long as the thunk object; the executable address belongs to this closure.
    let status = unsafe {
        ffi::ffi_prep_closure_loc(
            thunk.closure,
            cif_pointer,
            closure_entry,
            ptr::from_ref(thunk).cast_mut().cast(),
            thunk.code,
        )
    };
    if status != ffi::OK {
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("ffi_prep_closure failed with {status}"),
        ));
    }
    Ok(object)
}

/// libffi's entry for every thunk (`closure_fcn`).
unsafe extern "C" fn closure_entry(
    _: *mut FfiCif,
    result: *mut c_void,
    args: *mut *mut c_void,
    user_data: *mut c_void,
) {
    // SAFETY: the user data is the thunk this closure was prepared with, alive while C can
    // call it (its function object keeps it).
    let thunk = unsafe { &*user_data.cast::<Thunk>() };
    if gil::holds_gil() {
        // SAFETY: C calls back while the interpreter runs a `PyDLL` foreign call or a C
        // extension on this thread.
        let rt = unsafe { super::current_rt() };
        // SAFETY: libffi passes one value pointer per declared argument and a result buffer
        // for the declared result type.
        unsafe { call_python_object(rt, thunk, result.cast(), args) };
        return;
    }
    // CPython's callbacks run under `PyGILState_Ensure`: a foreign call released the GIL on
    // this thread (or C code calls from a thread of its own), so take it for the call.
    if !capi::is_initialized() {
        capi::fatal("ctypes: C code called into Python with no interpreter running on this thread");
    }
    // SAFETY: the C API is initialized; the matching release follows below on this thread.
    let state = unsafe { PyGILState_Ensure() };
    // SAFETY: this thread holds the GIL now; the foreign call that released it is suspended
    // below us, or the thread was adopted by the C API.
    let rt = unsafe { super::current_rt() };
    // SAFETY: as above.
    unsafe { call_python_object(rt, thunk, result.cast(), args) };
    // SAFETY: matches the `PyGILState_Ensure` above, on the same thread.
    unsafe { PyGILState_Release(state) };
}

unsafe extern "C" {
    /// The C API's `PyGILState_Ensure` (`crates/capi`): takes the GIL for the calling thread,
    /// adopting a thread x2 did not start.
    fn PyGILState_Ensure() -> c_int;
    /// The C API's `PyGILState_Release`.
    fn PyGILState_Release(state: c_int);
}

/// Reports the pending exception as unraisable with `prefix` and the callable's repr.
fn unraisable(rt: &mut Rt, prefix: &str, callable: Value) {
    let exception = rt.take_exception();
    let shown = super::repr_text(rt, callable).unwrap_or_else(|_| {
        rt.clear_exception();
        "<callable>".to_owned()
    });
    rt.report_unraisable(exception, Value::NONE, &format!("{prefix}{shown}"));
}

const fn narrow_kind(kind: u16) -> bool {
    matches!(
        kind,
        ffi::TYPE_SINT8
            | ffi::TYPE_UINT8
            | ffi::TYPE_SINT16
            | ffi::TYPE_UINT16
            | ffi::TYPE_SINT32
            | ffi::TYPE_UINT32
    )
}

/// Converts the arguments, calls the callable and stores its result (`_CallPythonObject`).
///
/// # Safety
/// `args` holds one pointer per argument type, each to a value of that type; `result` is a
/// buffer for the result type (at least `ffi_arg` wide).
unsafe fn call_python_object(rt: &mut Rt, thunk: &Thunk, result: *mut u8, args: *mut *mut c_void) {
    let converters = Gc::<tuple::Tuple>::downcast(thunk.converters.get()).expect("tuple");
    let callable = thunk.callable.get();
    let count = tuple::len(converters);
    let outcome: PyResult<()> = rooted(rt, count, |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            let converter = tuple::item(converters, index);
            // SAFETY: caller contract.
            let argument = unsafe { *args.add(index) }.cast::<u8>();
            let info = stginfo::from_type(converter);
            let converted = match info {
                Some(info)
                    if info.accessor.get().is_some()
                        && !stginfo::simple_instance(rt, converter) =>
                {
                    let accessor = info.accessor.get().expect("checked");
                    // SAFETY: the argument holds a value of this type.
                    unsafe { fields::get(rt, accessor, argument, info.size.get()) }
                }
                Some(info) => pycall::call(rt, converter, &[], Value::NONE).and_then(|object| {
                    let Some(data) = cdata::get(&object) else {
                        let shown = super::repr_text(rt, converter)?;
                        return Err(rt.raise(
                            Exc::TypeError,
                            format!(
                                "{shown} returned unexpected result of type {}",
                                rt.type_name(object)
                            ),
                        ));
                    };
                    // SAFETY: the argument holds `size` bytes of this type and the new
                    // instance owns as many.
                    unsafe {
                        ptr::copy_nonoverlapping(
                            argument,
                            data.ptr.get(),
                            info.size.get().max(0) as usize,
                        );
                    }
                    Ok(object)
                }),
                None => {
                    let shown = super::repr_text(rt, converter)?;
                    Err(rt.raise(
                        Exc::TypeError,
                        format!("cannot build parameter of type {shown}"),
                    ))
                }
            };
            let Ok(value) = converted else {
                unraisable(
                    rt,
                    &format!(
                        "Exception ignored while creating argument {index} for ctypes callback function "
                    ),
                    callable,
                );
                return Ok(());
            };
            slot.set(value);
        }
        let use_errno = thunk.flags & FUNCFLAG_USE_ERRNO != 0;
        if use_errno {
            super::swap_errno();
        }
        let returned = pycall::call(rt, callable, values, Value::NONE);
        if returned.is_err() {
            unraisable(
                rt,
                "Exception ignored while calling ctypes callback function ",
                callable,
            );
        }
        if use_errno {
            super::swap_errno();
        }
        let Ok(returned) = returned else {
            return Ok(());
        };
        let Some(setfunc) = thunk.setfunc else {
            return Ok(());
        };
        // SAFETY: plain read of a live libffi type description.
        let restype = unsafe { *thunk.restype_ffi };
        if setfunc.kind == Kind::Object {
            match super::object_new_ref(rt, returned) {
                // SAFETY: the result buffer holds a pointer.
                Ok(pointer) => unsafe { fields::write_pointer(result, pointer.cast()) },
                Err(_) => unraisable(
                    rt,
                    "Exception ignored while converting result of ctypes callback function ",
                    callable,
                ),
            }
            return Ok(());
        }
        let narrow = restype.size < 8 && narrow_kind(restype.kind);
        let mut narrow_buffer = [0_u8; 8];
        let target = if narrow {
            narrow_buffer.as_mut_ptr()
        } else {
            result
        };
        // SAFETY: the target holds a value of the result type.
        let stored = unsafe { fields::set(rt, setfunc, target, returned, restype.size as isize) };
        match stored {
            Ok(keep) => {
                if narrow {
                    let widened: u64 = match restype.kind {
                        ffi::TYPE_SINT8 => i64::from(narrow_buffer[0] as i8) as u64,
                        ffi::TYPE_UINT8 => u64::from(narrow_buffer[0]),
                        ffi::TYPE_SINT16 => {
                            i64::from(i16::from_ne_bytes([narrow_buffer[0], narrow_buffer[1]]))
                                as u64
                        }
                        ffi::TYPE_UINT16 => {
                            u64::from(u16::from_ne_bytes([narrow_buffer[0], narrow_buffer[1]]))
                        }
                        ffi::TYPE_SINT32 => i64::from(i32::from_ne_bytes(
                            narrow_buffer[..4].try_into().expect("4 bytes"),
                        )) as u64,
                        _ => u64::from(u32::from_ne_bytes(
                            narrow_buffer[..4].try_into().expect("4 bytes"),
                        )),
                    };
                    // SAFETY: the result buffer is at least `ffi_arg` (8 bytes) wide.
                    unsafe { result.cast::<u64>().write_unaligned(widened) };
                }
                if !keep.is_none()
                    && rt
                        .warn(Exc::RuntimeWarning, "memory leak in callback function.", 1)
                        .is_err()
                {
                    unraisable(
                        rt,
                        "Exception ignored while converting result of ctypes callback function ",
                        callable,
                    );
                }
            }
            Err(_) => unraisable(
                rt,
                "Exception ignored while converting result of ctypes callback function ",
                callable,
            ),
        }
        Ok(())
    });
    if outcome.is_err() {
        unraisable(
            rt,
            "Exception ignored while calling ctypes callback function ",
            callable,
        );
    }
}

/// Creates `CThunkObject`.
pub fn init_type(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "CThunkObject",
            module: "_ctypes",
            doc: Some("CThunkObject"),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&THUNK, ty);
    Ok(())
}
