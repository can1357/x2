//! `bun:test`'s `mock.module` in the module loader, and `internal:bun-mock-native`, the natives
//! `internal:bun/test/mock` needs for it.
//!
//! Bun consults its registry of module mocks (`onLoadPlugins.virtualModules`) whenever it
//! resolves or loads a module. Here `js_import` asks [`intercept`] first: once
//! `internal:bun/test/mock` has installed its hook (`setHook(fn)`, on the first
//! `mock.module()`), every `import` calls `fn(specifier, importerFile)`, which returns
//! `undefined` for a module that is not mocked, else `[module, undefined]`, or `[undefined,
//! evaluation]` while the factory's promise is pending: the promise that fulfills with the
//! module. The import binds the module's namespace ([`modules::exported`]), as every import
//! does. A pending evaluation is waited for nested, by every importer, an `import()` too: a
//! virtual module's export names come from the factory's result, so its namespace cannot exist
//! before the factory settles.
//!
//! - `setHook(fn)`: installs the import hook.
//! - `namespaceOf(module)`: the namespace an import of `module` binds (the module record of a
//!   module running ES code, else the module itself).
//! - `virtualNamespace(file, exports)`: a synthetic module record named `file` whose exports are
//!   the own enumerable string-keyed properties of `exports`, each read once, in order (a
//!   virtual module; `export *` from it and live bindings work as for any module).
//! - `overrideExport(namespace, name, value)`: JSC's
//!   `JSModuleNamespaceObject::overrideExportValue`: stores `value` in the binding the export
//!   resolves to (through re-exports and `export *`), so every import and re-export of it reads
//!   the new value; `false` when `name` resolves to no binding.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

use crate::registry::StateKey;
use crate::state::VmThread;

use super::promise::{self, PromiseState};
use super::{add_natives, arg, call_this, host, modules, rust_text, type_error, vm_of};

/// The specifier of the natives module.
const NATIVES_SPECIFIER: &str = "internal:bun-mock-native";

/// The natives module, built once per interpreter.
static MODULE: StateKey = StateKey::new("js.bun_mock_native");
/// The import hook `setHook` installed.
static HOOK: StateKey = StateKey::new("js.bun_mock_native.hook");

static FUNCTIONS: &[MethodDef] = &[
    // No `NativeSig`: called once per process; what it stores is called back as JavaScript.
    MethodDef::method("setHook", NativeFn::JsOneArg(set_hook)),
    // No `NativeSig`: may allocate a module's record.
    MethodDef::method("namespaceOf", NativeFn::JsOneArg(namespace_of)),
    // No `NativeSig`: reads the exports object's properties, which can run getters.
    MethodDef::method("virtualNamespace", NativeFn::Positional { min: 2, max: 2, f: virtual_namespace }),
    // No `NativeSig`: storing into a Python module's attribute can run Python code.
    MethodDef::method("overrideExport", NativeFn::Positional { min: 3, max: 3, f: override_export }),
];

/// `js_import`'s first step: the natives module for its specifier, the namespace of the mocked
/// module when the hook mocks `specifier` (args: `[specifier, importerFile]`), else `None` and
/// the import proceeds.
///
/// # Errors
/// What the hook raises (a factory's error, a non-object export), what waiting for a pending
/// factory raises (its rejection), and `ImportError` when nothing can settle it.
pub(super) fn intercept(rt: &mut Rt, spec: &str, args: &[Value]) -> PyResult<Option<Value>> {
    let vm = vm_of(rt);
    if spec == NATIVES_SPECIFIER {
        return module(vm).map(Some);
    }
    let hook = vm.state(&HOOK);
    if hook.is_unbound() || hook.is_undefined() {
        return Ok(None);
    }
    let result = call_this(&mut vm.rt, hook, Value::UNDEFINED, &[arg(args, 0), arg(args, 1)])?;
    let Some(pair) = Gc::<List>::exact(result) else {
        return Ok(None);
    };
    let module = list::item_at(pair, 0).unwrap_or(Value::UNDEFINED);
    let evaluation = list::item_at(pair, 1).unwrap_or(Value::UNDEFINED);
    if evaluation.is_undefined() {
        return modules::exported(&mut vm.rt, module).map(Some);
    }
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, evaluation);
        let vm = vm_of(rt);
        if promise::is_promise(&vm.rt, roots[0]) && promise::state(&vm.rt, roots[0]) == PromiseState::Pending {
            host::drive_until_settled(vm, roots[0])?;
        }
        // Settled now, unless nothing could settle it: then an `import()` would be handed
        // `undefined` for a module that does not exist yet.
        let module = host::block_on(vm, roots[0])?;
        if module.is_undefined() {
            return Err(vm.rt.raise(Exc::ImportError, "mock.module(): the factory's promise never settled"));
        }
        modules::exported(&mut vm.rt, module).map(Some)
    })
}

/// The `internal:bun-mock-native` module object.
fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    vm.set_state(&MODULE, value);
    add_natives(&mut vm.rt, Gc::<Dict>::exact(value).expect("fresh dict"), FUNCTIONS)?;
    Ok(value)
}

fn set_hook(rt: &mut Rt, _: Value, hook: Value) -> PyResult<Value> {
    vm_of(rt).set_state(&HOOK, hook);
    Ok(Value::UNDEFINED)
}

fn namespace_of(rt: &mut Rt, _: Value, module: Value) -> PyResult<Value> {
    modules::exported(rt, module)
}

fn virtual_namespace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(file) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Err(type_error(rt, "virtualNamespace() needs a file name"));
    };
    let exports = arg(args, 1);
    let env = dict::new(rt)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, env);
        let env = Gc::<Dict>::exact(roots[0]).expect("fresh dict");
        let mut keys = Vec::new();
        super::copy_enumerable(rt, exports, |rt, key, property| {
            if Gc::<Str>::exact(key).is_none() {
                return Ok(());
            }
            let value = property.read(rt, exports)?;
            dict::setitem(rt, env, key, value)?;
            keys.push(key);
            Ok(())
        })?;
        modules::synthetic(rt, env, &file, &keys)
    })
}

fn override_export(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (namespace, name, value) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if !modules::is_namespace(namespace) || Gc::<Str>::exact(name).is_none() {
        return Ok(Value::FALSE);
    }
    let stored = modules::override_export(rt, namespace, name, value)?;
    Ok(if stored { Value::TRUE } else { Value::FALSE })
}
