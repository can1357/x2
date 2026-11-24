//! A FileHandle's descriptor has one owner: a JS-side cell, a pending close, or a worker
//! packet. Dropping any of them closes it without depending on a JS finalizer or event loop.

use std::cell::RefCell;

use abi::Value;
use objects::native::{self, NativeObject};
use objects::{BuiltinType, PyResult, Rt, TypeFlags, typeops};

use super::ops::Descriptor;
use crate::VmThread;
use crate::js_runtime::{int_value, type_error, type_rt};
use crate::registry::TypeKey;

static FILE_OWNER: TypeKey = TypeKey::new("js.FileHandleOwner");

pub(in crate::js_runtime) struct Owner(RefCell<Option<Descriptor>>);

// SAFETY: the cell contains only an owned OS descriptor, no GC references.
unsafe impl NativeObject for Owner {}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(&mut vm.rt, &typeops::StaticTypeSpec {
        name: "FileHandleOwner", module: "js", doc: None, layout: native::layout(0), flags: TypeFlags::NONE, methods: &[],
    }, &[base])?;
    vm.register_type(&FILE_OWNER, ty);
    Ok(())
}

impl Owner {
    pub(in crate::js_runtime) fn new_value(rt: &mut Rt, fd: Option<Descriptor>) -> PyResult<Value> {
        let ty = type_rt(rt, &FILE_OWNER).expect("internal:fs initialized");
        native::alloc(rt, ty, Self(RefCell::new(fd)))
    }

    pub(in crate::js_runtime) fn fd(&self) -> i32 {
        self.0.borrow().as_ref().map_or(-1, |fd| fd.0)
    }

    pub(in crate::js_runtime) fn take(&self) -> Option<Descriptor> { self.0.take() }
}

fn owner<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Owner> {
    native::get::<Owner>(value).ok_or_else(|| type_error(rt, "Expected a FileHandle owner"))
}

pub(super) fn own(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = super::ops::int32_arg(rt, args[0], "fd")?;
    Owner::new_value(rt, Some(Descriptor(fd)))
}

pub(super) fn fd(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(int_value(i64::from(owner(rt, &args[0])?.fd())))
}

/// Synchronous close takes the number immediately before passing it to closeSync.
pub(super) fn release(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(int_value(i64::from(owner(rt, &args[0])?.take().map_or(-1, Descriptor::into_raw))))
}
