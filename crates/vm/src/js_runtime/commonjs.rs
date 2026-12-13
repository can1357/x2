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
//! Code that cannot observe any wrapper binding omits the prologue. For a main file,
//! `process.mainModule` materializes the same module from its pending filename.
//!
//! `internal:cjs` keeps Node's module cache in JavaScript and resolves through the shared
//! resolver ([`super::resolve`]); it reaches the VM through the natives of
//! `internal:modules` ([`natives`]). An `import` of a CommonJS file ([`import_into`]) goes
//! through the same cache, and its namespace is Bun's: `default` is `module.exports` (or
//! `exports.default` when `exports.__esModule` is set) and every own enumerable string-keyed
//! property of `module.exports` but `default` and `__esModule` is a named export.

use std::path::Path;

use abi::{FUNC_SLOT, Value};
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt};

use super::{
    add_natives, arg, call_this, library, load_path, loader, modules, name, rust_text, state_rt, str_is,
    tsconfig, type_error, vm_of,
};
use crate::registry::StateKey;
use crate::{VmThread, frame, import};

/// The `internal:modules` natives dict, built once per interpreter.
static NATIVES: StateKey = StateKey::new("js.commonjs.natives");

/// The entry file, kept rooted until its CommonJS wrapper is observed.
static PENDING_MAIN_FILE: StateKey = StateKey::new("js.commonjs.pending_main_file");
/// The entry module, or `TRUE` if its body completed without materializing it.
static MAIN_MODULE: StateKey = StateKey::new("js.commonjs.main_module");
/// The value assigned to `process.mainModule`, independent of the entry module.
static MAIN_MODULE_OVERRIDE: StateKey = StateKey::new("js.commonjs.main_module_override");

/// The names a CommonJS module's wrapper binds, in `wrapperArgs` order.
const WRAPPER_NAMES: [&str; 5] = ["exports", "require", "module", "__filename", "__dirname"];

static NATIVE_FUNCTIONS: &[MethodDef] = &[
    #[cfg(unix)]
    MethodDef::method("canonicalPath", NativeFn::JsOneArg(canonical_path)),
    MethodDef::method("pendingMainFile", NativeFn::JsNoArgs(pending_main_file)),
    MethodDef::method("mainModule", NativeFn::JsNoArgs(main_module)),
    MethodDef::method("registerMainModule", NativeFn::JsOneArg(register_main_module)),
    MethodDef::method("setMainModule", NativeFn::JsOneArg(set_main_module)),
    MethodDef::method("run", NativeFn::Positional { min: 1, max: 1, f: run }),
    // No `NativeSig`: loads library modules and imports Python modules.
    MethodDef::method("builtin", NativeFn::Positional { min: 1, max: 2, f: builtin }),
    // No `NativeSig`: the export's first read calls back into JavaScript.
    MethodDef::method("lazyExport", NativeFn::Positional { min: 3, max: 3, f: super::modules::lazy_export }),
    // No `NativeSig`: the property's first use calls back into JavaScript.
    MethodDef::method("lazyProperty", NativeFn::Positional { min: 6, max: 6, f: super::modules::lazy_property }),
    // No `NativeSig`: reads the file system and raises a `ResolveMessage` built by running
    // JavaScript (`internal:resolve-message`).
    MethodDef::method("resolve", NativeFn::Positional { min: 2, max: 3, f: loader::native_resolve }),
    MethodDef::method("resolveRequire", NativeFn::Positional { min: 3, max: 3, f: loader::native_resolve_require }),
    MethodDef::method("enablePlugins", NativeFn::Positional { min: 0, max: 4, f: super::plugins::enable }),
    // No `NativeSig`: as `resolve`.
    MethodDef::method("resolveSync", NativeFn::Positional { min: 0, max: 2, f: loader::native_resolve_sync }),
    // No `NativeSig`: throws a `ResolveMessage` built by running JavaScript.
    MethodDef::method("notFound", NativeFn::Positional { min: 3, max: 3, f: loader::native_not_found }),
    // No `NativeSig`: reads `bunfig.toml` once (a file system read with an allocating parse).
    MethodDef::method("loader", NativeFn::Positional { min: 1, max: 1, f: loader::native_loader }),
    // No `NativeSig`: parses data files, running JavaScript (`JSON.parse`) or Python
    // (`tomllib`).
    MethodDef::method("loadData", NativeFn::Positional { min: 2, max: 2, f: loader::native_load_data }),
    // ToString may call an object's JavaScript conversion hooks.
    MethodDef::method("parseJSONC", NativeFn::JsOneArg(parse_jsonc)),
    MethodDef::method("moduleLoadList", NativeFn::Positional { min: 0, max: 0, f: module_load_list }),
    // No `NativeSig`: may flush a Python stream, which runs Python.
    MethodDef::method("writeStdio", NativeFn::Positional { min: 2, max: 2, f: super::globals::write_stdio }),
    // No `NativeSig`: calls `list`, `__getitem__`, `decode` and property setters.
    MethodDef::method("environment", NativeFn::Positional { min: 2, max: 2, f: environment }),
    // No `NativeSig`: builds a fresh array (called once per process).
    MethodDef::method("builtinModules", NativeFn::Positional { min: 0, max: 0, f: loader::native_builtin_modules }),
    // No `NativeSig`: takes any value and answers from static tables; kept boxed because its
    // only caller is the once-per-request `isBuiltin` check.
    MethodDef::method("isBuiltin", NativeFn::Positional { min: 1, max: 1, f: loader::native_is_builtin }),
    MethodDef::method("setTsconfigDiagnostics", NativeFn::JsOneArg(tsconfig::set_diagnostics))
        .with_sig(&tsconfig::SET_DIAGNOSTICS_SIG),
];

/// Reserves the entry state slots at runtime installation, not while starting a main.
pub(super) fn init_main_state(vm: &mut VmThread) {
    start_main(vm, Value::UNBOUND);
}

/// Starts a new main, with `UNBOUND` as the file for ESM or a missing `__file__`.
pub(super) fn start_main(vm: &mut VmThread, file: Value) {
    vm.set_state(&PENDING_MAIN_FILE, file);
    vm.set_state(&MAIN_MODULE, Value::UNBOUND);
    vm.set_state(&MAIN_MODULE_OVERRIDE, Value::UNBOUND);
}

/// Marks the entry complete before the host runs its callbacks.
pub(super) fn finish_main(vm: &mut VmThread, result: Value) -> PyResult<Value> {
    let module = vm.state(&MAIN_MODULE);
    if module.is_unbound() || module == Value::TRUE {
        if !vm.state(&PENDING_MAIN_FILE).is_unbound() {
            vm.set_state(&MAIN_MODULE, Value::TRUE);
        }
        return Ok(result);
    }
    abi::rooted(&mut vm.rt, 2, |rt, roots| {
        roots.set(0, module);
        roots.set(1, result);
        let loaded = name(rt, "loaded")?;
        super::ops_helpers::set_prop(rt, module, loaded, Value::TRUE)?;
        Ok(result)
    })
}

fn pending_main_file(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let file = state_rt(rt, &PENDING_MAIN_FILE);
    Ok(if file.is_unbound() { Value::UNDEFINED } else { file })
}

fn main_module(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let assigned = state_rt(rt, &MAIN_MODULE_OVERRIDE);
    if !assigned.is_unbound() {
        return Ok(assigned);
    }
    let module = state_rt(rt, &MAIN_MODULE);
    Ok(if module.is_unbound() || module == Value::TRUE { Value::UNDEFINED } else { module })
}

fn register_main_module(rt: &mut Rt, _: Value, module: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let loaded = vm.state(&MAIN_MODULE) == Value::TRUE;
    vm.set_state(&PENDING_MAIN_FILE, Value::UNBOUND);
    vm.set_state(&MAIN_MODULE, module);
    vm.set_state(&MAIN_MODULE_OVERRIDE, Value::UNBOUND);
    Ok(Value::from_bool(loaded))
}

fn set_main_module(rt: &mut Rt, _: Value, module: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    vm.set_state(&PENDING_MAIN_FILE, Value::UNBOUND);
    vm.set_state(&MAIN_MODULE_OVERRIDE, module);
    Ok(Value::UNDEFINED)
}

/// Canonicalizes ordinary POSIX paths without calling Python. `undefined` leaves unusual
/// paths to `os.path.realpath(os.path.abspath(filename))`, including unresolved tails and
/// paths with `..`, which `abspath` collapses before following symlinks.
#[cfg(unix)]
fn canonical_path(rt: &mut Rt, _: Value, filename: Value) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(filename) else {
        return Ok(Value::UNDEFINED);
    };
    let path = super::borrowed_rust_text(&text);
    if matches!(&path, std::borrow::Cow::Owned(path) if path.contains('\u{fffd}')) {
        // `borrowed_rust_text` also uses this character to replace lone surrogates.
        return Ok(Value::UNDEFINED);
    }
    let path = Path::new(path.as_ref());
    if path.components().any(|part| part == std::path::Component::ParentDir) {
        return Ok(Value::UNDEFINED);
    }
    let Ok(resolved) = path.canonicalize() else {
        return Ok(Value::UNDEFINED);
    };
    let Some(resolved) = resolved.to_str() else {
        return Ok(Value::UNDEFINED);
    };
    if path.as_os_str() == std::ffi::OsStr::new(resolved) {
        return Ok(filename);
    }
    super::new_str(rt, resolved)
}

/// `moduleLoadList()`: the list behind `process.moduleLoadList` ([`library::load_list`]).
fn module_load_list(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    library::load_list(vm_of(rt))
}

/// `Bun.JSONC.parse(input)` uses the config reader, including its loose number grammar.
fn parse_jsonc(rt: &mut Rt, _: Value, input: Value) -> PyResult<Value> {
    if input.is_none() || input.is_undefined() {
        return Err(type_error(rt, "input must be a string"));
    }
    let text = super::js_to_string(rt, input)?;
    tsconfig::decode_jsonc(rt, &rust_text(Gc::<Str>::exact(text).expect("ToString returned a string")))
}

/// A function exported by the `internal:cjs` library module.
fn cjs_export(vm: &mut VmThread, export: &'static str) -> PyResult<Value> {
    let module = library::load(vm, "internal:cjs")?;
    modules::export_of(&mut vm.rt, module, export)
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
    if is_main {
        vm.set_state(&PENDING_MAIN_FILE, Value::UNBOUND);
    }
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

/// The natives of `internal:modules`: `run(filename)`, `builtin(name)`, the shared
/// resolver's `resolveRequire(request, referrer, load)` (the canonical ID, `null`, or a loaded
/// plugin's exports), `enablePlugins(resolveHook, loadHook, id, fileHooks)` (installs runtime plugin
/// callbacks), `resolveSync(specifier, from)` and `notFound(request, referrer, requireStack)`
/// ([`loader`]), `loader(filename)` and `loadData(filename, loader)` (a file's Bun loader and
/// a data file's value), `builtinModules()` and `isBuiltin(name)` (Bun's builtin names),
/// and the CommonJS entry's lazy `process.mainModule` state. `setTsconfigDiagnostics`
/// controls diagnostics (`bun test` never prints them).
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
/// `sys.modules`) and its namespace is the result, as is a Python file's module.
fn run(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(filename) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Err(type_error(rt, "run() needs a file name"));
    };
    let vm = vm_of(rt);
    let path = Path::new(&filename);
    if loader::Loader::of_path(&filename) == Some(loader::Loader::Python) {
        let module = load_path(vm, path)?;
        return modules::exported(&mut vm.rt, module);
    }
    tsconfig::visit_file(path);
    let code = import::compile_ts_file(vm, path, &filename)?;
    if !code.has_flags(CodeFlags::JS_COMMONJS) {
        // `require` of an ES module returns its namespace, whose `__esModule` then reads `true`.
        let module = load_path(vm, path)?;
        let namespace = modules::exported(&mut vm.rt, module)?;
        modules::mark_required(namespace);
        return Ok(namespace);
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

/// `environment(environ, list)`: the object `process.env` wraps. For each item of
/// `list(environ)` (`posix.environ` and `builtins.list` as the caller reads them), in order,
/// sets the property `text(key)` to `text(environ[key])`, where `text` keeps a string and
/// decodes anything else (the environment's `bytes`) with `decode("utf-8", "surrogateescape")`.
fn environment(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let environ = arg(args, 0);
    let keys = objects::call::call(rt, arg(args, 1), &[environ], Value::NONE)?;
    abi::rooted(vm_of(rt), 5, |vm, roots| {
        let rt = &mut vm.rt;
        roots.set(0, keys);
        let object = dict::new(rt)?;
        roots.set(1, object);
        let iterator = objects::container::iter(rt, keys)?;
        roots.set(4, iterator);
        while let Some(item) = objects::container::next(rt, iterator)? {
            roots.set(2, item);
            let key = environment_text(rt, item)?;
            roots.set(3, key);
            let value = objects::container::getitem(rt, environ, item)?;
            let value = environment_text(rt, value)?;
            super::ops_helpers::set_elem(rt, object, key, value)?;
        }
        Ok(object)
    })
}

/// A string as is; anything else `.decode("utf-8", "surrogateescape")`.
fn environment_text(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_str() {
        return Ok(value);
    }
    let encoding = objects::intern::intern_static(rt, "utf-8")?;
    let errors = objects::intern::intern_static(rt, "surrogateescape")?;
    if rt.is_exact(value, objects::BuiltinType::Bytes)
        && let Some(data) = Gc::<objects::bytes::Bytes>::downcast(value)
    {
        return objects::bytes::decode_builtin(rt, objects::bytes::as_bytes(&data), encoding, errors);
    }
    let decode = objects::intern::intern_static(rt, "decode")?;
    let method = objects::attribute::getattr(rt, value, decode)?;
    objects::call::call(rt, method, &[encoding, errors], Value::NONE)
}

/// `builtin(name)`: what `require` returns for a module the resolver names rather than a file
/// (`node:fs`, `bun:ffi`, `internal:blob`): a library module's `default` export, or its
/// namespace when it has none; for `py:<name>`, the Python module. `builtin(name, true)` is a
/// library module's namespace even when it has a `default` export (the library's own lazy
/// reads of a named export). A builtin x2 has no module for throws Bun's
/// `ERR_UNKNOWN_BUILTIN_MODULE` `ResolveMessage`.
fn builtin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(specifier) = Gc::<Str>::exact(arg(args, 0)).map(rust_text) else {
        return Err(type_error(rt, "builtin() needs a module specifier"));
    };
    let vm = vm_of(rt);
    if let Some(dotted) = specifier.strip_prefix("py:") {
        // `require` serves user code and the library alike: Python is about to be observed.
        crate::program::ensure_site(vm)?;
        let dotted = super::new_str(&mut vm.rt, dotted)?;
        return import::import_module(vm, dotted);
    }
    let Some(library_name) = super::resolve::library_specifier(&specifier).map(str::to_owned) else {
        let failure = super::resolve::Failure::UnknownBuiltin;
        return Err(loader::resolve_error(vm, &specifier, "", loader::ErrorKind::Require, &failure));
    };
    let module = library::load(vm, &library_name)?;
    let namespace = modules::exported(&mut vm.rt, module)?;
    if arg(args, 1) == Value::TRUE {
        return Ok(namespace);
    }
    let default = modules::export_of(&mut vm.rt, module, "default")?;
    Ok(if default.is_undefined() { namespace } else { default })
}

/// Fills `namespace`, a module importing the CommonJS file at `filename`, from that file's
/// `module.exports` (loaded through `internal:cjs`'s cache by `importCommonJS`) and gives it
/// the namespace record Bun's interop describes: `default` is `module.exports`, or
/// `exports.default` when `exports.__esModule` is truthy, and every own enumerable
/// string-keyed property but `default` and `__esModule` is also a named export (read once,
/// after the module ran, as Bun does). Like a module's code, names resolve in the JS globals,
/// the namespace's `__builtins__`.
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
    export_commonjs(&mut vm.rt, namespace, filename, exports, None)
}

/// Installs a snapshot of `module.exports` on the importing namespace, including its default.
pub(super) fn export_commonjs(
    rt: &mut Rt, namespace: Gc<Dict>, filename: &str, exports: Value, existing: Option<Value>,
) -> PyResult<()> {
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, exports);
        let mut keys = Vec::new();
        let default_key = name(rt, "default")?;
        let es_module_key = name(rt, "__esModule")?;
        let mut default = exports;
        if exports.is_heap() {
            let es_module = super::ops_helpers::get_prop(rt, exports, es_module_key)?;
            if super::js_truthy(es_module) {
                default = super::ops_helpers::get_prop(rt, exports, default_key)?;
            }
            super::copy_enumerable(rt, exports, |rt, key, property| {
                if Gc::<Str>::exact(key).is_none_or(|text| str_is(text, "default") || str_is(text, "__esModule")) {
                    return Ok(());
                }
                let value = property.read(rt, exports)?;
                dict::setitem(rt, namespace, key, value)?;
                keys.push(key);
                Ok(())
            })?;
        }
        dict::setitem(rt, namespace, default_key, default)?;
        keys.push(default_key);
        if let Some(record) = existing {
            modules::finish_synthetic(rt, record, &keys)?;
        } else {
            modules::synthetic(rt, namespace, filename, &keys)?;
        }
        Ok(())
    })
}
