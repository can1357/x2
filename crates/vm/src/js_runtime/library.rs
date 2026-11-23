//! The embedded TypeScript library and its per-interpreter module cache.

use abi::Value;
use compiler::cache::Blob;
use objects::dict::{self, Dict};
use objects::{Exc, Gc, Name, PyResult};

use crate::registry::StateKey;
use crate::{VmThread, import, module};

use super::{finish_module_evaluation, new_str};

/// Module code, indexed by exact `node:` or `internal:` specifier.
static LIBRARY: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/tslib.rs"));

static LOADED: StateKey = StateKey::new("js.library");
static BUFFER_CODECS: StateKey = StateKey::new("js.library.buffer_codecs");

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

/// Loads a built-in module into the JS cache; never registers it with the Python importer.
pub(super) fn load(vm: &mut VmThread, specifier: &str) -> PyResult<Value> {
    let index = LIBRARY
        .binary_search_by_key(&specifier, |&(name, _)| name)
        .map_err(|_| vm.rt.raise(Exc::ModuleNotFoundError, format_args!("Unknown builtin module '{specifier}'")))?;
    let cache = match Gc::<Dict>::exact(vm.state(&LOADED)) {
        Some(cache) => cache,
        None => {
            let value = dict::new(&mut vm.rt)?;
            vm.set_state(&LOADED, value);
            Gc::<Dict>::exact(value).expect("fresh dict")
        }
    };
    let key = new_str(&mut vm.rt, specifier)?;
    if let Some(value) = dict::lookup(&mut vm.rt, cache, key)? {
        return Ok(value);
    }

    let blob = Blob::from_static(LIBRARY[index].1).map_err(|error| {
        vm.rt.raise(Exc::SystemError, format_args!("{specifier}: invalid embedded code: {error}"))
    })?;
    let code = vm.load_blob(blob)?;
    let object = module::new(&mut vm.rt, key)?;
    let namespace = module::namespace(object);
    let file = vm.rt.name(Name::File);
    let filename = code.filename();
    dict::setitem(&mut vm.rt, namespace, file, filename)?;
    let value = object.value(&vm.rt);
    dict::setitem(&mut vm.rt, cache, key, value)?;
    let result = import::exec_ts_code(vm, namespace, code)
        .and_then(|result| finish_module_evaluation(vm, result));
    if let Err(raised) = result {
        let _ = dict::remove_fast(&mut vm.rt, cache, key);
        return Err(raised);
    }
    Ok(value)
}
