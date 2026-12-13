//! The embedded TypeScript library and its per-interpreter module cache.

use std::path::PathBuf;
use std::sync::LazyLock;

use abi::Value;
use compiler::cache::Blob;
use objects::dict::{self, Dict};
use objects::{Exc, Gc, Name, PyResult};

use crate::registry::StateKey;
use crate::{VmThread, import, module};

use super::{finish_module_evaluation, new_str};

/// Module code, indexed by exact `bun:`, `node:` or `internal:` specifier.
static LIBRARY: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/tslib.rs"));

static LOADED: StateKey = StateKey::new("js.library");
// The bytecode implementing a builtin is not the user-importable module of the
// same name. In particular, mocks, X2_TS_LIB and namespace edits cannot replace it.
static INTRINSIC: StateKey = StateKey::new("js.intrinsic_library");
static BUFFER_CODECS: StateKey = StateKey::new("js.library.buffer_codecs");
/// `process.moduleLoadList` once something read it: a list the loads append to.
static LOAD_LIST: StateKey = StateKey::new("js.library.load_list");
static OVERRIDE: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var_os("X2_TS_LIB").map(PathBuf::from));

/// Whether the embedded registry contains an exact specifier.
pub(super) fn contains(specifier: &str) -> bool {
    LIBRARY.binary_search_by_key(&specifier, |&(name, _)| name).is_ok()
}

/// Returns the native codec dictionary shared by self-hosted buffer modules.
pub(super) fn buffer_codecs(vm: &mut VmThread) -> PyResult<Value> {
    let value = vm.state(&BUFFER_CODECS);
    if !value.is_unbound() {
        return Ok(value);
    }
    let value = super::buffers::codec_natives(&mut vm.rt)?;
    vm.set_state(&BUFFER_CODECS, value);
    Ok(value)
}

/// The cached built-in module `specifier` once something loaded it; never loads it.
pub(super) fn loaded(vm: &mut VmThread, specifier: &str) -> PyResult<Option<Value>> {
    let Some(cache) = Gc::<Dict>::exact(vm.state(&LOADED)) else { return Ok(None) };
    let key = new_str(&mut vm.rt, specifier)?;
    dict::lookup(&mut vm.rt, cache, key)
}

/// Loads a built-in module into the JS cache; never registers it with the Python importer.
pub(super) fn load(vm: &mut VmThread, specifier: &str) -> PyResult<Value> {
    load_in(vm, specifier, &LOADED, true)
}

pub(super) fn intrinsic(vm: &mut VmThread, specifier: &'static str) -> PyResult<Value> {
    load_in(vm, specifier, &INTRINSIC, false)
}

fn load_in(vm: &mut VmThread, specifier: &str, registry: &'static StateKey, overrides: bool) -> PyResult<Value> {
    let index = LIBRARY
        .binary_search_by_key(&specifier, |&(name, _)| name)
        .map_err(|_| vm.rt.raise(Exc::ModuleNotFoundError, format_args!("Unknown builtin module '{specifier}'")))?;
    let cache = if let Some(cache) = Gc::<Dict>::exact(vm.state(registry)) {
        cache
    } else {
        let value = dict::new(&mut vm.rt)?;
        vm.set_state(registry, value);
        Gc::<Dict>::exact(value).expect("fresh dict")
    };
    let key = new_str(&mut vm.rt, specifier)?;
    if let Some(value) = dict::lookup(&mut vm.rt, cache, key)? {
        return Ok(value);
    }

    let module = instantiate(vm, specifier, index, key, Some(cache), overrides)?.0;
    if core::ptr::eq(registry, &LOADED)
        && let Some(list) = Gc::<objects::list::List>::exact(vm.state(&LOAD_LIST))
    {
        abi::rooted(vm, 1, |vm, roots| {
            roots.set(0, module);
            let entry = load_entry(&mut vm.rt, specifier)?;
            objects::list::append(&mut vm.rt, list, entry)
        })?;
    }
    Ok(module)
}

/// Node's name for a loaded library module in `process.moduleLoadList`: `NativeModule fs`
/// for `node:fs`, `NativeModule internal/fs/file-stream` for `internal:fs/file-stream`.
fn load_entry(rt: &mut objects::Rt, specifier: &str) -> PyResult<Value> {
    let shown = match specifier.split_once(':') {
        Some(("node", rest)) => rest.to_owned(),
        Some(("internal", rest)) => format!("internal/{rest}"),
        _ => specifier.to_owned(),
    };
    new_str(rt, &format!("NativeModule {shown}"))
}

/// `process.moduleLoadList`: one entry per library module loaded ([`load_entry`]), those
/// loaded so far in the order they were first requested, then every later load as it
/// finishes. The same list each time.
///
/// # Errors
/// Allocation failures.
pub(super) fn load_list(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&LOAD_LIST);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let list = objects::list::with_capacity(&mut vm.rt, 0)?;
    let value = list.value(&vm.rt);
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, value);
        if let Some(cache) = Gc::<Dict>::exact(vm.state(&LOADED)) {
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(cache, &mut cursor) {
                let Some(text) = Gc::<objects::string::Str>::exact(key) else { continue };
                let entry = load_entry(&mut vm.rt, &super::rust_text(text))?;
                objects::list::append(&mut vm.rt, list, entry)?;
            }
        }
        vm.set_state(&LOAD_LIST, roots[0]);
        Ok(roots[0])
    })
}

/// Separate private code for **all** functions of a kernel with helper loops
/// (sort's run detector, gallops and merges). Cloning only its exported entry
/// would still share the callback-taking inner loop PCs with other callers.
pub(super) fn fresh_intrinsic(vm: &mut VmThread, specifier: &'static str) -> PyResult<(Value, Gc<crate::code::Code>)> {
    let index = LIBRARY.binary_search_by_key(&specifier, |&(name, _)| name)
        .expect("embedded callback kernel");
    let key = new_str(&mut vm.rt, specifier)?;
    instantiate(vm, specifier, index, key, None, false)
}

fn instantiate(
    vm: &mut VmThread, specifier: &str, index: usize, key: Value,
    cache: Option<Gc<Dict>>, overrides: bool,
) -> PyResult<(Value, Gc<crate::code::Code>)> {
    let override_path = overrides.then(|| OVERRIDE.as_deref()).flatten().and_then(|root| {
        let (package, suffix) = specifier.split_once(':')?;
        let path = root.join(package).join(format!("{suffix}.ts"));
        path.is_file().then_some(path)
    });
    let embedded_buffer = specifier == "node:buffer" && override_path.is_none();
    let code = if let Some(path) = override_path {
        import::compile_ts_file(vm, &path, specifier)?
    } else {
        // SAFETY: the table contains only build_tslib's verified, embedded images.
        let blob = unsafe { Blob::from_embedded(LIBRARY[index].1) };
        vm.load_blob(blob)?
    };
    if !overrides {
        // Each private load gets a separate Code tree. Never hide frames based
        // on a user-controlled filename or module specifier.
        fn mark(code: Gc<crate::code::Code>) {
            code.add_jit_policy(crate::code::JitPolicy::NATIVE_BUILTIN);
            for &constant in code.consts() {
                if let Some(child) = Gc::<crate::code::Code>::downcast(constant) { mark(child); }
            }
        }
        crate::code::prepare_tree(vm, code)?;
        mark(code);
    }
    let object = module::new(&mut vm.rt, key)?;
    let namespace = module::namespace(object);
    let file = vm.rt.name(Name::File);
    let filename = code.filename();
    dict::setitem(&mut vm.rt, namespace, file, filename)?;
    let value = object.value(&vm.rt);
    abi::rooted(vm, 2, |vm, roots| {
        roots.set(0, value);
        roots.set(1, code.value(&vm.rt));
        if let Some(cache) = cache { dict::setitem(&mut vm.rt, cache, key, value)?; }
        let result = import::exec_ts_code(vm, namespace, code)
            .and_then(|result| finish_module_evaluation(vm, result));
        if let Err(raised) = result {
            if let Some(cache) = cache { let _ = dict::remove_fast(&mut vm.rt, cache, key); }
            return Err(raised);
        }
        if embedded_buffer {
            // `Buffer` is Node's function; the class it shares its prototype with is
            // `FastBuffer`, the one the VM constructs natively.
            let buffer = super::modules::export_of(&mut vm.rt, value, "Buffer")?;
            let key = super::name(&mut vm.rt, "prototype")?;
            let prototype = super::ops_helpers::get_prop(&mut vm.rt, buffer, key)?;
            if let Some(class) = super::class_prototype::class_of_prototype(&mut vm.rt, prototype)?
                && class.base.get() == super::type_rt(&vm.rt, &super::buffers::JS_TYPED_ARRAY_KINDS[super::buffers::ElemKind::U8 as usize])
                && class.base.get().is_some()
            {
                vm.register_type(&super::buffers::NODE_BUFFER, class);
            }
        }
        Ok((value, code))
    })
}
