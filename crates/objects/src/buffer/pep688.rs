//! Python exporters and the private owner wrapper required by PEP 688.

use core::cell::{Cell, RefCell};
use core::ptr;
use std::rc::Rc;

use abi::{RootRange, Value};
use gc::Tracer;

use crate::descr::NativeFunction;
use crate::native::NativeObject;
use crate::string::Str;
use crate::typeobj::MethodKind;
use crate::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, ValueCell, call, int,
    intern, mro, native, number, typeops,
};

use super::{
    BufferExport, BufferFlags, BufferLease, BufferProcs, MemoryView, acquire, from_export,
};

struct State {
    released: Cell<bool>,
}

pub(super) struct PythonExport {
    wrapper: ValueCell,
    state: RefCell<Option<Rc<State>>>,
}

impl Clone for PythonExport {
    fn clone(&self) -> Self {
        Self {
            wrapper: ValueCell::new(self.wrapper.get()),
            state: RefCell::new(self.state.borrow().clone()),
        }
    }
}

impl PythonExport {
    pub(super) fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.wrapper.get());
    }
    pub(super) const fn root(&self) -> Value {
        self.wrapper.get()
    }
}

struct Wrapper {
    owner: ValueCell,
    view: ValueCell,
}
// SAFETY: both Python references are traced; destruction touches only these inert Value cells.
unsafe impl NativeObject for Wrapper {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner.get());
        tracer.value(self.view.get());
    }
}

fn wrapper_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    let memoryview = rt.ty(BuiltinType::MemoryView);
    let cached = memoryview.native_data.get();
    if let Some(ty) = Gc::<Type>::downcast(cached) {
        return Ok(ty);
    }
    static METHODS: &[MethodDef] = &[MethodDef::method(
        "__release_buffer__",
        NativeFn::OneArg(dunder_release_buffer),
    )];
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "_buffer_wrapper",
            module: "builtins",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[],
    )?;
    let value = ty.value(rt);
    memoryview.native_data.set(rt, memoryview, value);
    Ok(ty)
}

fn special(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, name)?;
    let key = Gc::<Str>::exact(key).expect("interned identifier");
    Ok(mro::lookup(rt.type_of(value), key))
}

fn native_wrapper(
    ty: Gc<Type>,
    method: Value,
    slot: fn(&mut Rt, Value, Value) -> PyResult<Value>,
) -> bool {
    let Some(function) = Gc::<NativeFunction>::downcast(method) else {
        return false;
    };
    if !function
        .owner()
        .is_some_and(|owner| owner == ty || mro::is_subtype(ty, owner))
    {
        return false;
    }
    match function.def().kind {
        MethodKind::Method(NativeFn::OneArg(f)) => ptr::fn_addr_eq(f, slot),
        _ => false,
    }
}

/// Selects a Python override before a native provider, but keeps the native fast path for
/// immutable static types and inherited native __buffer__ wrapper descriptors.
pub(super) fn python_method(
    rt: &mut Rt,
    value: Value,
    native: Option<&'static BufferProcs>,
) -> PyResult<Option<Value>> {
    let ty = rt.type_of(value);
    if native.is_some() && !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return Ok(None);
    }
    let method = special(rt, value, "__buffer__")?;
    Ok(method.filter(|method| native.is_none() || !native_wrapper(ty, *method, dunder_buffer)))
}

pub(super) fn supports(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if rt.type_of(value).buffer_ops().is_some() {
        return Ok(true);
    }
    Ok(special(rt, value, "__buffer__")?.is_some())
}

pub(super) fn export(
    rt: &mut Rt,
    owner: Value,
    method: Value,
    flags: BufferFlags,
) -> PyResult<BufferExport> {
    let flag = int::from_i64(rt, i64::from(flags.bits() as i32))?;
    let view = call::call_method_value(rt, method, owner, &[flag], Value::NONE)?;
    if native::get::<MemoryView>(&view).is_none() {
        return Err(typeops::bad_result(
            rt,
            owner,
            "__buffer__",
            "a memoryview",
            view,
        ));
    }
    let mut export = acquire(rt, view, flags)?;
    let ty = wrapper_type(rt)?;
    let wrapper = native::alloc(
        rt,
        ty,
        Wrapper {
            owner: ValueCell::new(owner),
            view: ValueCell::new(view),
        },
    )?;
    export.object.set(wrapper);
    export.python.push(PythonExport {
        wrapper: ValueCell::new(wrapper),
        state: RefCell::new(Some(Rc::new(State {
            released: Cell::new(false),
        }))),
    });
    Ok(export)
}

/// A minimal rollback owner while the descriptor is moved into a fallible GC allocation.
pub(super) struct Construction {
    lease: Option<Rc<dyn BufferLease>>,
    records: Vec<PythonExport>,
}

pub(super) fn construction(export: &BufferExport) -> Option<Construction> {
    if export.python.is_empty() {
        return None;
    }
    Some(Construction {
        lease: export.lease.borrow().clone(),
        records: export.python.clone(),
    })
}

impl Construction {
    pub(super) fn release(self, rt: &mut Rt) {
        drop(self.lease);
        release_records(rt, &self.records);
    }
}

/// Releases Python callback groups once, after their native buffer acquisitions have ended.
/// GC payload destruction intentionally does not call this (Phase 7 finalizer work).
pub(super) fn release(rt: &mut Rt, export: &BufferExport) {
    release_records(rt, &export.python);
}

fn release_records(rt: &mut Rt, records: &[PythonExport]) {
    if records.is_empty() {
        return;
    }
    let values: Vec<Value> = records.iter().map(PythonExport::root).collect();
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: node and never-resized slots remain in this frame until unlink below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let pending = if rt.is_pending() {
        Some(rt.take_exception())
    } else {
        None
    };
    for record in records {
        let state = record.state.borrow_mut().take();
        if let Some(state) = state
            && Rc::strong_count(&state) == 1
            && !state.released.replace(true)
        {
            let value = record.wrapper.get();
            if let Some(wrapper) = native::get::<Wrapper>(&value) {
                let owner = wrapper.owner.get();
                let view = wrapper.view.get();
                let result = special(rt, owner, "__release_buffer__").and_then(|method| {
                    // An inherited slot descriptor is not a Python release callback. The
                    // returned view still owns its own acquisition and releases it itself.
                    let method = method.filter(|method| {
                        !native_wrapper(rt.type_of(owner), *method, dunder_release_buffer)
                    });
                    method.map_or(Ok(Value::NONE), |method| {
                        call::call_method_value(rt, method, owner, &[view], Value::NONE)
                    })
                });
                if result.is_err() {
                    let message = format!(
                        "Exception ignored in __release_buffer__ of {}",
                        rt.type_name(owner)
                    );
                    rt.report_pending_unraisable(Value::NONE, &message);
                }
                wrapper.owner.set_immediate(Value::NONE);
                wrapper.view.set_immediate(Value::NONE);
            }
        }
        record.wrapper.set_immediate(Value::NONE);
    }
    if let Some(pending) = pending {
        let _ = rt.raise_value(pending);
    }
    // SAFETY: linked above; no fallible return can bypass unlink.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
}

/// Implements a native exporter's __buffer__, bypassing Python subclass overrides of it.
pub fn dunder_buffer(rt: &mut Rt, this: Value, flags: Value) -> PyResult<Value> {
    let flags = number_flags(rt, flags)?;
    let export = super::acquire_native(rt, this, flags)?;
    from_export(rt, this, export)
}

fn number_flags(rt: &mut Rt, flags: Value) -> PyResult<BufferFlags> {
    let flags = number::index(rt, flags)?;
    let Some(flags) = int::to_i64(flags).and_then(|value| i32::try_from(value).ok()) else {
        return Err(rt.raise(Exc::OverflowError, "buffer flags out of range"));
    };
    Ok(BufferFlags::from_bits(flags as u32))
}

/// Implements bytearray/memoryview/_`buffer_wrapper`.__`release_buffer`__(`exported_view`).
pub fn dunder_release_buffer(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let Some(view) = native::get::<MemoryView>(&value) else {
        return Err(rt.raise(Exc::TypeError, "expected a memoryview object"));
    };
    if view.visible.get() != this {
        return Err(rt.raise(Exc::ValueError, "memoryview's buffer is not this object"));
    }
    super::methods::release(rt, value)
}
