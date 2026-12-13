//! Python imports and keyword calls for the self-hosted JS library.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, call, tuple};

use crate::registry::StateKey;
use crate::{VmThread, import};

use super::{add_natives, ops_helpers, own_keys, type_error, vm_of};

static MODULE: StateKey = StateKey::new("js.library.py");
static METHODS: &[MethodDef] = &[
    MethodDef::static_method("callKw", NativeFn::Positional { min: 3, max: 3, f: call_kw }),
    MethodDef::static_method("importModule", NativeFn::OneArg(import_module)),
    MethodDef::static_method("importLibrary", NativeFn::OneArg(import_library)),
    MethodDef::static_method("defineLazyExports", NativeFn::Positional { min: 3, max: 3, f: define_lazy_exports }),
];

/// Returns the interpreter-local Python interop helpers without modifying `sys.modules`.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    abi::rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let target = Gc::<Dict>::exact(value).expect("fresh dict");
        add_natives(&mut vm.rt, target, METHODS)?;
        vm.set_state(&MODULE, value);
        Ok(value)
    })
}

fn import_module(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    if Gc::<Str>::exact(name).is_none() {
        return Err(type_error(rt, "Python module name must be a string"));
    }
    import::import_module(vm_of(rt), name)
}

/// Loads a built-in library module (`internal:…`, `node:…`) on first use and returns its
/// export namespace.
fn import_library(rt: &mut Rt, _: Value, specifier: Value) -> PyResult<Value> {
    let Some(specifier) = Gc::<Str>::exact(specifier) else {
        return Err(type_error(rt, "Library specifier must be a string"));
    };
    let module = super::library::load(vm_of(rt), &super::rust_text(specifier))?;
    super::modules::exported(rt, module)
}

/// `defineLazyExports(import.meta, holder, names)`: accessor-backed exports of the calling
/// library module ([`super::modules::define_lazy_exports`]).
fn define_lazy_exports(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    super::modules::define_lazy_exports(rt, args[0], args[1], args[2]).map(|()| Value::UNDEFINED)
}

fn call_kw(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [callee, positional, keywords] = *args else { unreachable!("native arity") };
    let Some(positional) = Gc::<List>::exact(positional) else {
        return Err(type_error(rt, "callKw positional arguments must be an array"));
    };
    if Gc::<Dict>::exact(keywords).is_none() {
        return Err(type_error(rt, "callKw keyword arguments must be an object"));
    }
    abi::rooted(rt, 1, |rt, anchor| {
        let keys = own_keys(rt, keywords)?;
        anchor.set(0, keys.value(rt));
        let name_count = list::len(keys);
        let positional_count = list::len(positional);
        let name_start = positional_count + name_count;
        abi::rooted(rt, name_start + name_count + 1, |rt, slots| {
            for index in 0..positional_count {
                slots.set(index, list::item_at(positional, index).expect("positional argument"));
            }
            let mut count = 0;
            for index in 0..name_count {
                let key = list::item_at(keys, index).expect("enumerated keyword");
                let value = ops_helpers::get_prop(rt, keywords, key)?;
                if !value.is_undefined() {
                    slots.set(positional_count + count, value);
                    slots.set(name_start + count, key);
                    count += 1;
                }
            }
            let kwnames = if count == 0 {
                Value::NONE
            } else {
                tuple::from_slice(rt, &slots[name_start..name_start + count])?
            };
            slots.set(name_start + name_count, kwnames);
            call::call(rt, callee, &slots[..positional_count + count], kwnames)
        })
    })
}
