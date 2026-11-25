//! Native half of runtime `Bun.plugin`. The registry installs its two dispatch functions
//! directly, so looking them up cannot recursively import the registry. Loaded modules have
//! stable namespace objects, published before their source runs (including during cycles).

use abi::Value;
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{Gc, MethodDef, Name, NativeFn, PyResult, Rt, descr};

use super::{asyncfn, borrowed_rust_text, buffers, call_this, commonjs, host, library, modules, name, new_str,
    ops_helpers::get_prop, promise, tsconfig, type_error, vm_of};
use crate::code::Code;
use crate::registry::StateKey;
use crate::state::VmThread;

static RESOLVE: StateKey = StateKey::new("js.plugin.resolve");
static LOAD: StateKey = StateKey::new("js.plugin.load");
static MODULES: StateKey = StateKey::new("js.plugin.modules");
/// Which file-namespace dispatches can succeed. Updated at registration, not from paths
/// or filesystem state: a new hook/factory is effective even within another callback.
static FILE_HOOKS: StateKey = StateKey::new("js.plugin.file_hooks");
const FILE_RESOLVE: i64 = 1;
const FILE_LOAD: i64 = 2;

pub(super) fn enabled(vm: &VmThread) -> bool { !vm.state(&RESOLVE).is_unbound() }

pub(super) fn enable(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    if args.is_empty() {
        for key in [&RESOLVE, &LOAD, &MODULES, &FILE_HOOKS] { vm.set_state(key, Value::UNBOUND); }
        return Ok(Value::UNDEFINED);
    }
    if args.len() != 4 || !super::is_callable(&vm.rt, args[0]) || !super::is_callable(&vm.rt, args[1])
        || !args[3].is_int()
    {
        return Err(type_error(&mut vm.rt, "enablePlugins requires resolve and load functions and file hook flags"));
    }
    if let Some(cache) = Gc::<Dict>::exact(vm.state(&MODULES)) {
        if let Some(&id) = args.get(2).filter(|id| id.is_str()) {
            let _ = dict::remove_fast(&mut vm.rt, cache, id);
        }
    } else {
        let cache = dict::new(&mut vm.rt)?;
        vm.set_state(&MODULES, cache);
    }
    vm.set_state(&RESOLVE, args[0]);
    vm.set_state(&LOAD, args[1]);
    vm.set_state(&FILE_HOOKS, args[3]);
    Ok(Value::UNDEFINED)
}

/// The importer embedded in a virtual module's bytecode is its full, namespaced ID.
pub(super) fn id(namespace: &str, path: &str) -> String {
    if namespace == "file" { path.to_owned() } else { format!("{namespace}:{path}") }
}

pub(super) fn is_virtual(vm: &VmThread, id: Value) -> bool {
    Gc::<Dict>::exact(vm.state(&MODULES)).is_some_and(|cache| dict::lookup_fast(&vm.rt, cache, id).flatten().is_some())
}

fn field(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Value> {
    let key = name(rt, key)?;
    get_prop(rt, object, key)
}

pub(super) fn resolve(vm: &mut VmThread, specifier: &str, from: &str) -> PyResult<Option<(String, String)>> {
    if !specifier.contains(':') {
        // Without a prefix only the file group or a registered factory can resolve it.
        // Bun also skips extensionless relative imports (the last dot is followed by
        // '/'), and a factory ID cannot start with '.'. Leave dotted paths and namespace
        // prefixes to the full eligibility check, including file: URL decoding.
        if vm.state(&FILE_HOOKS).as_int() & FILE_RESOLVE == 0
            || (specifier.starts_with('.') && specifier.rsplit_once('.').is_some_and(|(_, suffix)| suffix.starts_with('/')))
        {
            return Ok(None);
        }
    }
    let hook = vm.state(&RESOLVE);
    abi::rooted(&mut vm.rt, 2, |rt, roots| {
        let specifier = new_str(rt, specifier)?;
        roots.set(0, specifier);
        let from = new_str(rt, from)?;
        let result = call_this(rt, hook, Value::UNDEFINED, &[specifier, from])?;
        if result.is_undefined() { return Ok(None); }
        roots.set(1, result);
        let namespace = field(rt, result, "namespace")?;
        let namespace = Gc::<Str>::exact(namespace).ok_or_else(|| type_error(rt, "plugin namespace must be a string"))?;
        let namespace = super::rust_text(namespace);
        let path = field(rt, result, "path")?;
        let path = Gc::<Str>::exact(path).ok_or_else(|| type_error(rt, "plugin path must be a string"))?;
        Ok(Some((namespace, super::rust_text(path))))
    })
}

// A private fixed-size list, traced by the VM. ID/ENV/NS are immutable. WAIT holds the
// continuation of an async onLoad; CJS holds the actual Module during and after CJS execution.
const ID: usize = 0;
const ENV: usize = 1;
const NS: usize = 2;
const WAIT: usize = 3;
const CJS: usize = 4;

fn item(entry: Gc<List>, index: usize) -> Value { list::item_at(entry, index).expect("plugin entry field") }
fn set(rt: &mut Rt, entry: Gc<List>, index: usize, value: Value) -> PyResult<()> {
    list::setitem(rt, entry, super::int_value(index as i64), value)
}

pub(super) fn load(vm: &mut VmThread, namespace: &str, path: &str, require: bool) -> PyResult<Option<Value>> {
    let Some(cache) = Gc::<Dict>::exact(vm.state(&MODULES)) else { return Ok(None) };
    if namespace == "file" && vm.state(&FILE_HOOKS).as_int() & FILE_LOAD == 0 {
        return Ok(None);
    }
    let hook = vm.state(&LOAD);
    crate::scratch::rooted(vm, 6, |vm, roots| {
        let path_value = new_str(&mut vm.rt, path)?;
        roots.set(0, path_value);
        let key = if namespace == "file" { path_value } else { new_str(&mut vm.rt, &id(namespace, path))? };
        roots.set(1, key);
        // A callback can clear or replace the registry. Keep this cache and its entry alive
        // until this particular load completes, without publishing into a replacement cache.
        roots.set(2, cache.value(&vm.rt));
        if let Some(entry) = dict::lookup(&mut vm.rt, cache, key)? {
            let entry = Gc::<List>::exact(entry).ok_or_else(|| type_error(&mut vm.rt, "recursive onLoad for the same module"))?;
            roots.set(3, entry.value(&vm.rt));
            return exports(vm, entry, require).map(Some);
        }
        let ns = if namespace == "file" { name(&mut vm.rt, "file")? } else { new_str(&mut vm.rt, namespace)? };
        roots.set(3, ns);
        dict::setitem(&mut vm.rt, cache, key, Value::NONE)?;
        let result = call_this(&mut vm.rt, hook, Value::UNDEFINED, &[path_value, ns]);
        // A factory may register a replacement factory for itself, evicting our marker.
        // The result still belongs to this importer, not to the replacement registration.
        let publish = dict::lookup_fast(&vm.rt, cache, key).flatten() == Some(Value::NONE);
        if publish { let _ = dict::remove_fast(&mut vm.rt, cache, key); }
        let result = result?;
        if result.is_undefined() { return Ok(None); }
        roots.set(3, result);
        let asynchronous = promise::is_promise(&vm.rt, result);
        if asynchronous && require {
            promise::mark_handled(&vm.rt, result);
            return Err(type_error(&mut vm.rt, "require() does not support pending onLoad promises; use import()"));
        }
        let env = dict::new(&mut vm.rt)?;
        roots.set(4, env);
        let storage = Gc::<Dict>::exact(env).expect("fresh dict");
        let file = vm.rt.name(Name::File);
        dict::setitem(&mut vm.rt, storage, file, key)?;
        let text = Gc::<Str>::exact(key).expect("module ID");
        let module = modules::synthetic(&mut vm.rt, storage, &borrowed_rust_text(&text), &[])?;
        roots.set(5, module);
        let entry = list::from_slice(&mut vm.rt, &[key, env, module, Value::NONE, Value::NONE])?;
        roots.set(5, entry);
        if publish { dict::setitem(&mut vm.rt, cache, key, entry)?; }
        let entry = Gc::<List>::exact(entry).expect("plugin entry");
        let outcome = if asynchronous {
            let bound = entry.value(&vm.rt);
            asyncfn::then_native(vm, result, &FINISH_LOAD, None, bound).and_then(|pending| {
                set(&mut vm.rt, entry, WAIT, pending)?;
                exports(vm, entry, require)
            })
        } else {
            install(vm, entry, result).and_then(|evaluation| {
                super::finish_module_evaluation(vm, evaluation)?;
                exports(vm, entry, require)
            })
        };
        if outcome.is_err() && dict::lookup_fast(&vm.rt, cache, key).flatten() == Some(entry.value(&vm.rt)) {
            let _ = dict::remove_fast(&mut vm.rt, cache, key);
        }
        outcome.map(Some)
    })
}

/// A pending loader installs into the *same* namespace that concurrent imports have been
/// given. Returning the module's evaluation promise chains its top-level await to the load.
static FINISH_LOAD: MethodDef = MethodDef::method("finishPluginLoad", NativeFn::OneArg(finish_load));
fn finish_load(rt: &mut Rt, entry: Value, result: Value) -> PyResult<Value> {
    let entry = Gc::<List>::exact(entry).expect("bound plugin entry");
    // During evaluation a cyclic import must see the partial namespace rather than wait
    // on this very callback. The host tracks any remaining top-level await for importers.
    set(rt, entry, WAIT, Value::NONE)?;
    install(vm_of(rt), entry, result)
}

fn exports(vm: &mut VmThread, entry: Gc<List>, require: bool) -> PyResult<Value> {
    let pending = item(entry, WAIT);
    if !pending.is_none() {
        if require && promise::state(&vm.rt, pending) == promise::PromiseState::Pending {
            return Err(type_error(&mut vm.rt, "require() does not support pending onLoad promises; use import()"));
        }
        host::block_on(vm, pending)?;
    }
    let namespace = item(entry, NS);
    if require {
        let module = item(entry, CJS);
        if !module.is_none() { return field(&mut vm.rt, module, "exports"); }
        host::finish_cached_import(vm, namespace)?;
        modules::mark_required(namespace);
    }
    Ok(namespace)
}

/// Install a loader receipt, returning the module evaluation result (possibly a promise).
fn install(vm: &mut VmThread, entry: Gc<List>, result: Value) -> PyResult<Value> {
    let env = Gc::<Dict>::exact(item(entry, ENV)).expect("plugin globals");
    let file = Gc::<Str>::exact(item(entry, ID)).expect("module ID");
    let id = borrowed_rust_text(&file);
    let loader = field(&mut vm.rt, result, "loader")?;
    let loader = Gc::<Str>::exact(loader).ok_or_else(|| type_error(&mut vm.rt, "plugin loader must be a string"))?;
    let loader = borrowed_rust_text(&loader);
    if loader == "object" {
        let exports = field(&mut vm.rt, result, "exports")?;
        return snapshot(&mut vm.rt, entry, exports, false);
    }
    let contents = field(&mut vm.rt, result, "contents")?;
    let string;
    let shared_bytes;
    let source = if let Some(text) = Gc::<Str>::exact(contents) {
        string = text;
        borrowed_rust_text(&string)
    } else if let Some((ptr, len)) = buffers::view_bytes(&contents) {
        let shared = buffers::view_parts(&contents).flatten()
            .and_then(|view| buffers::array_buffer(&view.buffer).map(|b| b.is_shared())).unwrap_or(false);
        let bytes = if shared {
            // Other workers can write a SharedArrayBuffer while the parser runs. Snapshot
            // with atomic byte reads; never hand the parser a Rust slice of shared memory.
            shared_bytes = (0..len).map(|i| {
                // SAFETY: the validated span is live and byte-aligned; shared stores never shrink.
                unsafe { core::sync::atomic::AtomicU8::from_ptr(ptr.add(i)).load(core::sync::atomic::Ordering::Relaxed) }
            }).collect::<Vec<_>>();
            shared_bytes.as_slice()
        } else if len == 0 {
            &[]
        } else {
            // SAFETY: the local view is rooted through `result`; its owner cannot mutate
            // the span while Rust compiles it or copies it into a JS string.
            unsafe { core::slice::from_raw_parts(ptr, len) }
        };
        String::from_utf8_lossy(bytes)
    } else {
        return Err(type_error(&mut vm.rt, "plugin contents must be a string or ArrayBufferView"));
    };
    let source = source.strip_prefix('\u{feff}').unwrap_or(&source);
    let dialect = match loader.as_ref() {
        "js" | "jsx" => ts::Dialect::JavaScript,
        "ts" | "tsx" => ts::Dialect::TypeScript,
        data => {
            let text = new_str(&mut vm.rt, source)?;
            let value = crate::scratch::rooted(vm, 1, |vm, roots| {
                roots.set(0, text);
                data_value(vm, data, text)
            })?;
            return snapshot(&mut vm.rt, entry, value, true);
        }
    };
    let jsx = matches!(loader.as_ref(), "js" | "jsx" | "tsx").then(tsconfig::jsx_options);
    let unit = ts::compile_module_with_dialect(source, &id, dialect, jsx)
        .map_err(|error| super::syntax_error(&mut vm.rt, format_args!("{id}: {error}")))?;
    let code = crate::code::load_owned(vm, unit)?;
    if !code.has_flags(CodeFlags::JS_COMMONJS) {
        return crate::import::exec_ts_code(vm, env, code);
    }
    // The bridge sets up Node's wrapper before entering the same VM bytecode evaluator.
    let fields = [entry.value(&vm.rt), code.value(&vm.rt)];
    crate::scratch::rooted(vm, 1, |vm, roots| {
        roots.set(0, fields[1]);
        let bound = tuple::from_slice(&mut vm.rt, &fields)?;
        roots.set(0, bound);
        let run = descr::new_native_function(&mut vm.rt, &RUN_COMMONJS, bound)?;
        roots.set(0, run);
        let cjs = library::load(vm, "internal:cjs")?;
        let wrap = modules::export_of(&mut vm.rt, cjs, "runPluginCommonJS")?;
        call_this(&mut vm.rt, wrap, Value::UNDEFINED, &[item(entry, ID), run])
    })
}

static RUN_COMMONJS: MethodDef = MethodDef::method("runPluginCode", NativeFn::OneArg(run_commonjs));
fn run_commonjs(rt: &mut Rt, bound: Value, module: Value) -> PyResult<Value> {
    let bound = Gc::<Tuple>::exact(bound).expect("plugin code and entry");
    let values = tuple::as_slice(&bound);
    let entry = Gc::<List>::exact(values[0]).expect("plugin entry");
    let code = Gc::<Code>::downcast(values[1]).expect("compiled source");
    let env = Gc::<Dict>::exact(item(entry, ENV)).expect("plugin globals");
    set(rt, entry, CJS, module)?;
    crate::import::exec_ts_code(vm_of(rt), env, code)?;
    let exports = field(rt, module, "exports")?;
    let file = Gc::<Str>::exact(item(entry, ID)).expect("module ID");
    commonjs::export_commonjs(rt, env, &borrowed_rust_text(&file), exports, Some(item(entry, NS)))?;
    Ok(Value::UNDEFINED)
}

fn data_value(vm: &mut VmThread, loader: &str, source: Value) -> PyResult<Value> {
    let object = match loader {
        "text" => return Ok(source),
        "jsonc" => {
            let source = Gc::<Str>::exact(source).expect("source text");
            return tsconfig::decode_jsonc(&mut vm.rt, &borrowed_rust_text(&source));
        }
        "json" => {
            let globals = vm.state(&super::JS_BUILTINS_KEY);
            field(&mut vm.rt, globals, "JSON")?
        }
        "toml" | "yaml" => {
            let (id, export) = if loader == "toml" { ("internal:bun/toml", "TOML") } else { ("internal:bun/yaml", "YAML") };
            let module = library::load(vm, id)?;
            modules::export_of(&mut vm.rt, module, export)?
        }
        _ => return Err(type_error(&mut vm.rt, format_args!("unsupported plugin loader: {loader}"))),
    };
    let parse = field(&mut vm.rt, object, "parse")?;
    call_this(&mut vm.rt, parse, object, &[source])
}

fn snapshot(rt: &mut Rt, entry: Gc<List>, exports: Value, default: bool) -> PyResult<Value> {
    let env = Gc::<Dict>::exact(item(entry, ENV)).expect("plugin globals");
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, exports);
        let mut keys = Vec::new();
        if super::is_js_object(exports) {
            super::copy_enumerable(rt, exports, |rt, key, prop| {
                if key.is_str() {
                    let value = prop.read(rt, exports)?;
                    dict::setitem(rt, env, key, value)?;
                    keys.push(key);
                }
                Ok(())
            })?;
        }
        if default {
            let key = name(rt, "default")?;
            dict::setitem(rt, env, key, exports)?;
            keys.push(key);
        }
        modules::finish_synthetic(rt, item(entry, NS), &keys)?;
        Ok(Value::UNDEFINED)
    })
}
