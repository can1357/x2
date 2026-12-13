//! Native text streams and universal-newline incremental decoding.

use core::cell::{Cell, RefCell};

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, buffer, bytes, call,
    int, intern, native, number, repr, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::{bind, call_method, closed_error, default, getattr, integer, size, ty, unsupported};

mod codec;
mod newline;
mod wrapper;

/// Reports a text wrapper's owned binary layer for shutdown protection.
pub(super) fn shutdown_children(this: Value) -> Option<[Value; 2]> {
    wrapper::shutdown_children(this)
}

/// Sets the text wrapper's native finalizing flag.
pub(super) fn prepare_finalizer(this: Value) -> bool {
    wrapper::prepare_finalizer(this)
}

/// Marks a canonical standard text wrapper for VM-managed shutdown.
pub(super) fn mark_standard(this: Value) -> bool {
    wrapper::mark_standard(this)
}

/// Recognizes canonical standard text wrappers.
pub(super) fn is_standard(this: Value) -> bool {
    wrapper::is_standard(this)
}

pub(super) use wrapper::{buffer_of, inner_layer, is_wrapper};

pub use codec::CODEC as TEXT_CODEC;
pub use wrapper::{exact_pair_fits, exact_write, exact_write_pair, exact_write_plan};
pub(crate) use wrapper::{exact_print_fits, exact_write_print};
#[cfg(unix)]
pub(crate) use wrapper::write_direct;
pub(super) use wrapper::{find_either_unit, find_unit};

/// Registry identity of `_io.TextIOWrapper`.
pub static TEXT_IO_WRAPPER: TypeKey = TypeKey::new("_io.TextIOWrapper");
/// Registry identity of `_io.IncrementalNewlineDecoder`.
pub static INCREMENTAL_NEWLINE_DECODER: TypeKey = TypeKey::new("_io.IncrementalNewlineDecoder");

fn barrier(rt: &Rt, this: Value) {
    if let Some(object) = objects::object_of(this) {
        rt.barrier_object(object);
    }
}

fn optional_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Option<Value>> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, object, name)
}

fn text(rt: &mut Rt, value: Value, parameter: &str) -> PyResult<Gc<string::Str>> {
    Gc::<string::Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "{parameter} must be str or None, not {}",
                rt.type_name(value)
            ),
        )
    })
}

fn tuple_state(rt: &mut Rt, value: Value) -> PyResult<(Value, Value)> {
    let Some(state) = Gc::<tuple::Tuple>::downcast(value) else {
        return Err(rt.raise(Exc::TypeError, "state argument must be a tuple"));
    };
    if tuple::len(state) != 2 {
        return Err(rt.raise(Exc::TypeError, "setstate(): illegal state argument"));
    }
    Ok((tuple::item(state, 0), tuple::item(state, 1)))
}

/// Registers both public text types without creating an `_io` module.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&TEXT_IO_WRAPPER).is_some()
        && vm.registered_type(&INCREMENTAL_NEWLINE_DECODER).is_some()
    {
        return Ok(());
    }
    codec::install(vm)?;
    let decoder = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "IncrementalNewlineDecoder",
            module: "_io",
            doc: Some("Codec used when reading a file in universal newlines mode."),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: newline::METHODS,
        },
        &[],
    )?;
    typeops::set_native_allocator(&mut vm.rt, decoder, &newline::ALLOCATOR)?;
    vm.register_type(&INCREMENTAL_NEWLINE_DECODER, decoder);
    let base = vm
        .registered_type(&super::TEXT_IO_BASE)
        .expect("TextIOBase installed");
    let wrapper = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "TextIOWrapper",
            module: "_io",
            doc: Some("Character and line based layer over a buffered binary stream."),
            layout: super::layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: wrapper::METHODS,
        },
        &[base],
    )?;
    typeops::set_native_allocator(&mut vm.rt, wrapper, &wrapper::ALLOCATOR)?;
    vm.register_type(&TEXT_IO_WRAPPER, wrapper);
    Ok(())
}
