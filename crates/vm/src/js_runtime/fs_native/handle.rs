//! A FileHandle's descriptor has one owner: a JS-side cell, a pending close, or a worker
//! packet. Dropping any of them closes it without depending on a JS finalizer or event loop.

use std::cell::RefCell;
use std::sync::Arc;

use abi::Value;
use objects::native::{self, NativeObject};
use objects::{BuiltinType, PyResult, Rt, TypeFlags, typeops};

use super::ops::Descriptor;
use crate::VmThread;
use crate::js_runtime::{int_value, type_error, type_rt};
use crate::registry::TypeKey;

static FILE_OWNER: TypeKey = TypeKey::new("js.FileHandleOwner");

pub(in crate::js_runtime) struct Owner(RefCell<Option<Arc<Descriptor>>>);

// SAFETY: the cell contains only an owned OS descriptor, no GC references.
unsafe impl NativeObject for Owner {}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = super::super::native_expando::new_type(&mut vm.rt, &typeops::StaticTypeSpec {
        name: "FileHandleOwner", module: "js", doc: None, layout: native::layout(0), flags: TypeFlags::NONE, methods: &[],
    }, &[base])?;
    vm.register_type(&FILE_OWNER, ty);
    Ok(())
}

impl Owner {
    pub(in crate::js_runtime) fn new_value(rt: &mut Rt, fd: Arc<Descriptor>) -> PyResult<Value> {
        let ty = type_rt(rt, &FILE_OWNER).expect("internal:fs initialized");
        native::alloc(rt, ty, Self(RefCell::new(Some(fd))))
    }

    pub(in crate::js_runtime) fn fd(&self) -> i32 {
        self.0.borrow().as_ref().map_or(-1, |fd| fd.0)
    }

    /// A native job keeps the descriptor alive even if terminate() destroys its JS wrapper
    /// and all its pending promises before the filesystem thread returns.
    pub(super) fn lease(&self, rt: &mut Rt) -> PyResult<Arc<Descriptor>> {
        self.0.borrow().clone().ok_or_else(|| type_error(rt, "FileHandle is detached"))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
    pub(in crate::js_runtime) fn movable(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|fd| Arc::strong_count(fd) == 1)
    }

    pub(in crate::js_runtime) fn take(&self) -> Option<Arc<Descriptor>> { self.0.take() }

    pub(super) fn close(&self, rt: &mut Rt) -> PyResult<Descriptor> {
        let fd = self.take().ok_or_else(|| type_error(rt, "FileHandle is detached"))?;
        Arc::try_unwrap(fd).map_err(|busy| {
            self.0.replace(Some(busy));
            type_error(rt, "FileHandle has outstanding filesystem requests")
        })
    }
}

pub(super) fn fd(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(native::get::<Owner>(&args[0]).map_or(Value::UNDEFINED, |owner| int_value(i64::from(owner.fd()))))
}

pub(super) fn close_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let owner = native::get::<Owner>(&args[0]).ok_or_else(|| type_error(rt, "Expected a FileHandle owner"))?;
    super::ops::Request::Close(owner.close(rt)?).execute().map_err(|error| super::ops::failure(rt, error))?;
    Ok(Value::UNDEFINED)
}