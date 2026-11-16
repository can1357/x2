//! Exception reduction uses native args and dict storage, not overridable attribute getters.
//!
//! An allocated empty instance dict is still included. `AttributeError` copies state and adds
//! args/name (not obj); `ImportError` copies only when one of its extra fields is present.

use abi::Value;

use crate::attribute;
use crate::call;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::intern;
use crate::layout::Gc;
use crate::mro;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;
use crate::tuple::{self, Tuple};

use super::receiver;

fn instance_dict(this: Value) -> Value {
    let instance = receiver(this);
    instance
        .fields()
        .get(usize::from(instance.ty().layout().dict_field))
}

fn reduction(rt: &mut Rt, this: Value, args: Value, state: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    if state.is_unbound() {
        tuple::from_slice(rt, &[class, args])
    } else {
        tuple::from_slice(rt, &[class, args, state])
    }
}

/// `BaseException`.__reduce__: preserve args and the existing dict, including an empty one.
pub(super) fn base_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    reduction(rt, this, receiver(this).args.get(), instance_dict(this))
}

/// `BaseException`.__setstate__: apply dict entries through normal attribute assignment.
pub(super) fn setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    if state.is_none() {
        return Ok(Value::NONE);
    }
    let Some(state) = Gc::<Dict>::downcast(state) else {
        return Err(rt.raise(Exc::TypeError, "state is not a dictionary"));
    };
    let mut cursor = 0;
    while let Some((name, value)) = dict::next_item(state, &mut cursor) {
        // Re-read the dictionary after each callback: __setattr__ may resize or clear it.
        attribute::setattr(rt, this, name, value)?;
    }
    Ok(Value::NONE)
}

/// `OSError`.__reduce__: append filename and optional filename2 to a two-item args tuple.
pub(super) fn os_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    let original_args = instance.args.get();
    let args = Gc::<Tuple>::downcast(original_args).expect("exception args is a tuple");
    let filename = instance.detail(2).get();
    let filename2 = instance.detail(3).get();
    let args = if tuple::len(args) == 2 && !filename.is_unbound() {
        let errno = tuple::item(args, 0);
        let message = tuple::item(args, 1);
        if filename2.is_unbound() {
            tuple::from_slice(rt, &[errno, message, filename])?
        } else {
            tuple::from_slice(rt, &[errno, message, filename, Value::NONE, filename2])?
        }
    } else {
        original_args
    };
    reduction(rt, this, args, instance_dict(this))
}

fn copied_state(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = instance_dict(this);
    if state.is_unbound() {
        return dict::new(rt);
    }
    // Call dict's own copy descriptor, not a dict subclass's override; cached hashes and
    // keys are copied without invoking user __hash__ methods.
    let key = intern::intern_static(rt, "copy")?;
    let key = Gc::<Str>::exact(key).expect("interned name is exact str");
    let method = mro::lookup(rt.ty(BuiltinType::Dict), key).expect("dict defines copy");
    call::call_method_value(rt, method, state, &[], Value::NONE)
}

fn add_member(rt: &mut Rt, state: Gc<Dict>, name: &'static str, value: Value) -> PyResult<()> {
    let name = intern::intern_static(rt, name)?;
    dict::setitem(rt, state, name, value)
}

/// `ImportError`.__reduce__: preserve `name/path/name_from` only when their slots are present.
pub(super) fn import_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    if [1, 2, 3]
        .iter()
        .all(|&index| instance.detail(index).get().is_unbound())
    {
        return base_reduce(rt, this);
    }
    let state = copied_state(rt, this)?;
    let dict = Gc::<Dict>::exact(state).expect("copied state is an exact dict");
    for (name, index) in [("name", 1), ("path", 2), ("name_from", 3)] {
        let value = instance.detail(index).get();
        if !value.is_unbound() {
            add_member(rt, dict, name, value)?;
        }
    }
    reduction(rt, this, instance.args.get(), state)
}

/// `AttributeError`.__getstate__: return a fresh state dict containing args and optional name.
pub(super) fn attribute_getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    let state = copied_state(rt, this)?;
    let dict = Gc::<Dict>::exact(state).expect("copied state is an exact dict");
    let name = instance.detail(0).get();
    if !name.is_unbound() {
        add_member(rt, dict, "name", name)?;
    }
    add_member(rt, dict, "args", instance.args.get())?;
    Ok(state)
}

/// `AttributeError`.__reduce__: use the native state getter even if a subclass overrides it.
pub(super) fn attribute_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = attribute_getstate(rt, this)?;
    reduction(rt, this, receiver(this).args.get(), state)
}
