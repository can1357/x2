//! A FileHandle's descriptor has one owner: a JS-side cell, a pending close, or a worker
//! packet. Dropping any of them closes it without depending on a JS finalizer or event loop.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use abi::Value;
use objects::native::{self, NativeObject};
use objects::{BuiltinType, PyResult, Rt, TypeFlags, typeops};

use super::ops::Descriptor;
use crate::VmThread;
use crate::js_runtime::{int_value, type_error, type_rt, vm_of};
use crate::registry::TypeKey;

static FILE_OWNER: TypeKey = TypeKey::new("js.FileHandleOwner");

pub(in crate::js_runtime) struct Owner {
    fd: RefCell<Option<Arc<Descriptor>>>,
    /// `FileHandle.prototype.getAsyncId`'s id: one per owner, never reused in the process.
    async_id: u64,
}

/// The next owner's async id.
static ASYNC_IDS: AtomicU64 = AtomicU64::new(1);

// SAFETY: the cell contains only an owned OS descriptor, no GC references.
unsafe impl NativeObject for Owner {}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if type_rt(&vm.rt, &FILE_OWNER).is_some() {
        return Ok(());
    }
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = super::super::native_expando::new_type(&mut vm.rt, &typeops::StaticTypeSpec {
        name: "FileHandle", module: "js", doc: None, layout: native::layout(0), flags: TypeFlags::NONE, methods: &[],
    }, &[base])?;
    vm.register_type(&FILE_OWNER, ty);
    Ok(())
}

impl Owner {
    pub(in crate::js_runtime) fn new_value(rt: &mut Rt, fd: Arc<Descriptor>) -> PyResult<Value> {
        let ty = match type_rt(rt, &FILE_OWNER) {
            Some(ty) => ty,
            None => {
                install(vm_of(rt))?;
                type_rt(rt, &FILE_OWNER).expect("FileHandle owner type installed")
            }
        };
        native::alloc(rt, ty, Self { fd: RefCell::new(Some(fd)), async_id: ASYNC_IDS.fetch_add(1, Ordering::Relaxed) })
    }

    pub(in crate::js_runtime) fn fd(&self) -> i32 {
        self.fd.borrow().as_ref().map_or(-1, |fd| fd.0)
    }

    /// The id `FileHandle.prototype.getAsyncId` reports.
    pub(in crate::js_runtime) const fn async_id(&self) -> u64 {
        self.async_id
    }

    /// A native job keeps the descriptor alive even if terminate() destroys its JS wrapper
    /// and all its pending promises before the filesystem thread returns.
    pub(super) fn lease(&self, rt: &mut Rt) -> PyResult<Arc<Descriptor>> {
        self.fd.borrow().clone().ok_or_else(|| type_error(rt, "FileHandle is detached"))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
    pub(in crate::js_runtime) fn movable(&self) -> bool {
        self.fd.borrow().as_ref().is_some_and(|fd| Arc::strong_count(fd) == 1)
    }

    pub(in crate::js_runtime) fn take(&self) -> Option<Arc<Descriptor>> { self.fd.take() }

    pub(super) fn close(&self, rt: &mut Rt) -> PyResult<Descriptor> {
        let fd = self.take().ok_or_else(|| type_error(rt, "FileHandle is detached"))?;
        Arc::try_unwrap(fd).map_err(|busy| {
            self.fd.replace(Some(busy));
            type_error(rt, "FileHandle has outstanding filesystem requests")
        })
    }

    /// Closes the descriptor now: the system call's outcome.
    ///
    /// # Errors
    /// `TypeError` when jobs still hold the descriptor or it is gone.
    pub(in crate::js_runtime) fn close_now(&self, rt: &mut Rt) -> PyResult<std::io::Result<()>> {
        let fd = self.close(rt)?;
        Ok(super::ops::Request::Close(fd).execute().map(drop))
    }
}

pub(super) fn fd(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(native::get::<Owner>(&args[0]).map_or(Value::UNDEFINED, |owner| int_value(i64::from(owner.fd()))))
}