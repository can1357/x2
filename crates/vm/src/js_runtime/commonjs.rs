//! CommonJS modules: the module system Node gives a `.cjs` file and a `.js` or `.ts` file
//! without ES module syntax ([`ts::compile_module`]; their code has
//! `CodeFlags::JS_COMMONJS`).
//!
//! A CommonJS module's code binds its wrapper names itself: its prologue calls
//! `JsImport("internal:commonjs", filename)` ([`bind`]), which asks `internal:cjs`
//! (`wrapperArgs`) for the file's `exports`, `require`, `module`, `__filename` and
//! `__dirname` and stores them, with `this` (the initial `module.exports`), in the globals of
//! the calling frame. The module object is the one the running `require` created for the
//! file; without one the file is a new main module (its globals' `__name__` is
//! `"__main__"`) or a module of its own. So `x2 FILE`, `exec` of a module's code and the
//! import system run CommonJS code alike.
//!
//! `internal:cjs` keeps Node's module cache and resolution in JavaScript; it reaches the VM
//! through the natives of `internal:modules` ([`natives`]). An `import` of a CommonJS file
//! ([`import_into`]) goes through the same cache: the namespace holds `default`
//! (`module.exports`) and the own enumerable string-keyed properties of `module.exports`.

use std::path::Path;

use abi::{FUNC_SLOT, Value};
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, attribute};

use super::{
    add_natives, arg, call_this, library, load_path, name, rust_text, str_is, tsconfig, type_error,
    vm_of,
};
use crate::registry::StateKey;
use crate::{VmThread, frame, import};

/// The `internal:modules` natives dict, built once per interpreter.
static NATIVES: StateKey = StateKey::new("js.commonjs.natives");

/// The names a CommonJS module's wrapper binds, in `wrapperArgs` order.
const WRAPPER_NAMES: [&str; 5] = ["exports", "require", "module", "__filename", "__dirname"];

static NATIVE_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("run", NativeFn::Positional { min: 1, max: 1, f: run }),
    MethodDef::method("builtin", NativeFn::Positional { min: 1, max: 1, f: builtin }),
    MethodDef::method("has", NativeFn::Positional { min: 1, max: 1, f: has }),
    MethodDef::method("tsconfig", NativeFn::JsTwoArgs(tsconfig::require_resolve))
        .with_sig(&tsconfig::REQUIRE_RESOLVE_SIG),
    MethodDef::method("setTsconfigDiagnostics", NativeFn::JsOneArg(tsconfig::set_diagnostics))
        .with_sig(&tsconfig::SET_DIAGNOSTICS_SIG),
];

/// A function exported by the `internal:cjs` library module.
fn cjs_export(vm: &mut VmThread, export: &'static str) -> PyResult<Value> {
    let module = library::load(vm, "internal:cjs")?;
    let key = name(&mut vm.rt, export)?;
    attribute::getattr(&mut vm.rt, module, key)
}

/// `JsImport("internal:commonjs", filename)`, the prologue of a CommonJS module's code:
/// binds the wrapper names and `this` in the globals of the calling frame.
///
/// # Errors
/// A call from outside a module frame, and `wrapperArgs`'s failures.
pub(super) fn bind(vm: &mut VmThread, filename: Value) -> PyResult<Value> {
    // SAFETY: an intrinsic runs with its caller's complete frame published; the bottom
    // sentinel has a zero function word.
    let function = unsafe { frame::header(vm.rt.thread().base, FUNC_SLOT) };
    if function.to_bits() == 0 {
        return Err(vm.rt.raise(
            Exc::SystemError,
            "internal:commonjs is bound only by a CommonJS module's code",
        ));
    }
    // SAFETY: a non-sentinel frame holds its exact function.
    let globals = unsafe { crate::function::frame_function(function) }.globals();
    let Some(globals) = Gc::<Dict>::downcast(globals) else {
        return Err(type_error(&mut vm.rt, "a CommonJS module needs dict globals"));
    };
    let name_key = vm.rt.name(Name::DunderName);
    let is_main = dict::lookup(&mut vm.rt, globals, name_key)?
        .and_then(Gc::<Str>::exact)
        .is_some_and(|text| str_is(text, "__main__"));
    let wrapper = cjs_export(vm, "wrapperArgs")?;
    let args = [filename, Value::from_bool(is_main)];
    let values = call_this(&mut vm.rt, wrapper, Value::UNDEFINED, &args)?;
    let Some(values) = Gc::<List>::exact(values) else {
        return Err(type_error(&mut vm.rt, "wrapperArgs must return an array"));
    };
    for (index, key) in WRAPPER_NAMES.into_iter().enumerate() {
        let value = list::item_at(values, index).unwrap_or(Value::UNDEFINED);
        let key = name(&mut vm.rt, key)?;
        dict::setitem(&mut vm.rt, globals, key, value)?;
    }
    let exports = list::item_at(values, 0).unwrap_or(Value::UNDEFINED);
    let this_key = name(&mut vm.rt, "this")?;
    dict::setitem(&mut vm.rt, globals, this_key, exports)?;
    Ok(Value::UNDEFINED)
}

/// The natives of `internal:modules`: `run(filename)`, `builtin(specifier)`, `has(specifier)`,
/// `tsconfig(request, fromDir)` (the file the enclosing `tsconfig.json` maps a `require`
/// request to, else `undefined`) and `setTsconfigDiagnostics(enabled)` (off for `bun test`,
/// which never prints tsconfig diagnostics).
///
/// # Errors
/// Allocation failures.
pub(super) fn natives(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&NATIVES);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(value).expect("fresh dict");
    add_natives(&mut vm.rt, storage, NATIVE_FUNCTIONS)?;
    vm.set_state(&NATIVES, value);
    Ok(value)
}

/// `run(filename)`: evaluates the source file `filename` (an absolute path) for `require`.
/// A CommonJS file runs in globals of its own (its prologue binds the module `require`
/// is loading) and the result is `undefined`; an ES module is imported (or found in
/// `sys.modules`) and its module object is the result.
fn run(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(filename) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Err(type_error(rt, "run() needs a file name"));
    };
    let vm = vm_of(rt);
    let path = Path::new(&filename);
    tsconfig::visit_file(path);
    let code = import::compile_ts_file(vm, path, &filename)?;
    if !code.has_flags(CodeFlags::JS_COMMONJS) {
        return load_path(vm, path);
    }
    let scope = dict::new(&mut vm.rt)?;
    let scope = Gc::<Dict>::exact(scope).expect("fresh dict");
    let file = arg(args, 0);
    for key in [Name::DunderName, Name::File] {
        let key = vm.rt.name(key);
        dict::setitem(&mut vm.rt, scope, key, file)?;
    }
    import::exec_ts_code(vm, scope, code)?;
    Ok(Value::UNDEFINED)
}

/// `builtin(specifier)`: what `require` returns for the built-in library module `specifier`
/// (`node:fs`, `bun:ffi`): its `default` export, or its namespace when it has none.
fn builtin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(specifier) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Err(type_error(rt, "builtin() needs a module specifier"));
    };
    let vm = vm_of(rt);
    let module = library::load(vm, &specifier)?;
    let key = name(&mut vm.rt, "default")?;
    Ok(attribute::getattr_opt(&mut vm.rt, module, key)?.unwrap_or(module))
}

/// `has(specifier)`: whether the library has the built-in module `specifier`.
fn has(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(specifier) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Ok(Value::FALSE);
    };
    Ok(Value::from_bool(library::contains(&specifier)))
}

/// Fills `namespace`, a module importing the CommonJS file at `filename`, from that file's
/// `module.exports` (loaded through `internal:cjs`'s cache by `importCommonJS`): `default`
/// is `module.exports` and every own enumerable string-keyed property is also a named
/// export. Like a module's code, names resolve in the JS globals, the namespace's
/// `__builtins__`.
///
/// # Errors
/// The module's failures.
pub(crate) fn import_into(vm: &mut VmThread, namespace: Gc<Dict>, filename: &str) -> PyResult<()> {
    let builtins = super::builtins_dict(vm)?;
    let builtins_key = vm.rt.name(Name::Builtins);
    dict::setitem(&mut vm.rt, namespace, builtins_key, builtins)?;
    let load = cjs_export(vm, "importCommonJS")?;
    let file = super::new_str(&mut vm.rt, filename)?;
    let exports = call_this(&mut vm.rt, load, Value::UNDEFINED, &[file])?;
    if exports.is_heap() {
        super::copy_enumerable(&mut vm.rt, exports, |rt, key, property| {
            if Gc::<Str>::exact(key).is_none_or(|text| str_is(text, "default")) {
                return Ok(());
            }
            let value = property.read(rt, exports)?;
            dict::setitem(rt, namespace, key, value)
        })?;
    }
    let default_key = name(&mut vm.rt, "default")?;
    dict::setitem(&mut vm.rt, namespace, default_key, exports)
}
