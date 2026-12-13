//! The module loader of `import` and `import()`: resolution ([`super::resolve`]), the choice
//! of Bun loader for the resolved file, and the module that loader produces.
//!
//! - **Loader choice.** The `type` import attribute (`with { type: "text" }`) names the
//!   loader; without one, `bunfig.toml`'s `[loader]` table (read once from the working
//!   directory, as Bun reads it at startup) maps the file's extension, else Bun's default for
//!   the extension. An extension Bun has no loader for is loaded with `file` by an import
//!   (and as JavaScript by `require`). x2 adds `python` for `.py` files.
//! - **Code** (`js`, `jsx`, `ts`, `tsx`): the module system's module for the file, its
//!   namespace once evaluated ([`super::modules`]); a CommonJS file's namespace is built
//!   from `module.exports` ([`super::commonjs::import_into`]).
//! - **Data** (`json`, `jsonc`, `toml`, `text`, `file`): a synthetic namespace, cached per
//!   file and loader as Bun caches each (path, loader) pair: an object's own properties and
//!   `default` (the object), or `__esModule` and `default` for any other JSON value and for
//!   `file` (the absolute path), or `default` alone for `text`.
//! - **`napi`** (`.node` addons) goes through `require`, which loads addons.
//!
//! A specifier that does not resolve throws Bun's `ResolveMessage` ([`resolve_error`]).

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Gc, PyResult, Raised, Rt};

use super::resolve::{self, Failure, Kind, Resolved};
use super::{JS_BUILTINS_KEY, call_this, library, load_path, modules, name, new_str, rust_text, tsconfig, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

/// The data modules loaded so far, by `"<path>\0<loader>"`.
static DATA_MODULES: StateKey = StateKey::new("js.loader.data");

/// What a failed resolution was for: it picks the message, `code` and `importKind`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// `import`, `import()`, `import.meta.resolve`, `Bun.resolveSync`.
    Import,
    /// `require` and `require.resolve`.
    Require,
}

/// Imports `specifier` from the file `from` (a path, a library specifier, or empty for the
/// working directory) with the `type` attribute `with_type`: what the import binds (a
/// namespace object, or a Python module for `py:`).
///
/// # Errors
/// A `ResolveMessage` for a specifier that does not resolve; what loading raises.
pub(crate) fn import(vm: &mut VmThread, specifier: &str, from: &str, with_type: Option<&str>) -> PyResult<Value> {
    let resolved = match route(vm, specifier, from, Request::Import)? {
        Ok(Target::Standard(resolved)) => resolved,
        Ok(Target::Loaded(value)) => return Ok(value),
        Ok(Target::Id(_)) => unreachable!("not a resolution-only request"),
        Err(failure @ Failure::PackageNotFound(_)) => {
            if let Some(ns) = super::load_registered_module(vm, specifier)? {
                return Ok(ns);
            }
            if is_python_name(specifier) {
                return import_python_fallback(vm, specifier, from, &failure);
            }
            return Err(resolve_error(vm, specifier, from, ErrorKind::Import, &failure));
        }
        Err(failure) => return Err(resolve_error(vm, specifier, from, ErrorKind::Import, &failure)),
    };
    match resolved {
        Resolved::Builtin(builtin) => {
            if let Some(library_name) = resolve::library_specifier(builtin) {
                let module = library::load(vm, library_name)?;
                return modules::exported(&mut vm.rt, module);
            }
            if let Some(ns) = super::load_registered_module(vm, builtin)? {
                return Ok(ns);
            }
            Err(resolve_error(vm, specifier, from, ErrorKind::Import, &Failure::UnknownBuiltin))
        }
        Resolved::Internal(internal) => {
            let module = library::load(vm, &internal)?;
            modules::exported(&mut vm.rt, module)
        }
        Resolved::Python(dotted) => {
            ensure_site_for(vm, from)?;
            let module_name = new_str(&mut vm.rt, &dotted)?;
            crate::import::import_module(vm, module_name)
        }
        Resolved::File(path) => load_file(vm, &path, with_type),
    }
}

/// Runs a JS main's deferred `site` ([`crate::program::ensure_site`]) before a Python import
/// from `from`, unless `from` is a library module: the program then sees `sys.path`,
/// `site-packages` and the effects of `.pth` files and `sitecustomize` as Python would. The
/// library imports only built-in modules (`py:sys`, `py:time`) before user code asks for
/// Python, and any other module runs `site` through the importer.
fn ensure_site_for(vm: &mut VmThread, from: &str) -> PyResult<()> {
    if crate::program::site_pending(vm) && !library::contains(from) {
        crate::program::ensure_site(vm)?;
    }
    Ok(())
}

/// The three consumers of the runtime module resolver. A resolution-only call must not
/// run onLoad, even when the target has never been loaded.
#[derive(Clone, Copy)]
enum Request {
    Import,
    Require,
    ResolveRequire,
}

enum Target {
    Standard(Resolved),
    Loaded(Value),
    Id(String),
}

fn route(
    vm: &mut VmThread,
    specifier: &str,
    from: &str,
    request: Request,
) -> PyResult<Result<Target, Failure>> {
    let kind = if matches!(request, Request::Import) { Kind::Import } else { Kind::Require };
    if !super::plugins::enabled(vm) || specifier.starts_with("internal:") || from.starts_with("internal:") {
        return Ok(resolve::resolve(specifier, || referrer_dir(from), kind).map(Target::Standard));
    }

    let resolution_only = matches!(request, Request::ResolveRequire);
    let require = matches!(request, Request::Require);
    let redirected = super::plugins::resolve(vm, specifier, from)?;
    let mut path = specifier;
    if let Some((namespace, target)) = &redirected {
        if resolution_only {
            return Ok(Ok(Target::Id(super::plugins::id(namespace, target))));
        }
        if let Some(value) = super::plugins::load(vm, namespace, target, require)? {
            return Ok(Ok(Target::Loaded(value)));
        }
        if namespace != "file" {
            return Ok(Err(Failure::ModuleNotFound));
        }
        path = target;
    }

    // The query identifies this module instance, not a different file on disk. File hooks
    // receive the full ID, including cache-busting tags used by source transformers.
    let (base, suffix) = if path.starts_with('/') || path.starts_with("file://") || resolve::is_relative(path) {
        path.find('?').map_or((path, ""), |n| path.split_at(n))
    } else {
        (path, "")
    };
    let resolved = resolve::resolve(base, || referrer_dir(from), kind);
    if let Ok(Resolved::File(filename)) = &resolved {
        let path_with_suffix;
        let id = if suffix.is_empty() { filename.as_str() } else {
            path_with_suffix = format!("{filename}{suffix}");
            &path_with_suffix
        };
        if !resolution_only && redirected.as_ref().is_none_or(|(_, target)| target != id)
            && let Some(value) = super::plugins::load(vm, "file", id, require)?
        {
            return Ok(Ok(Target::Loaded(value)));
        }
    }
    Ok(resolved.map(Target::Standard))
}

/// Whether `specifier` is a dotted Python module name (`asyncio`, `os.path`).
fn is_python_name(specifier: &str) -> bool {
    !specifier.is_empty()
        && specifier.split('.').all(|part| {
            part.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                && part.chars().all(|c| c.is_alphanumeric() || c == '_')
        })
}

/// x2's interop for a bare specifier no package provides: the Python module of that name
/// (as `py:<name>`), so `import asyncio from "asyncio"` keeps working; when Python has no
/// such module either, the import fails with Bun's `ResolveMessage`.
fn import_python_fallback(vm: &mut VmThread, specifier: &str, from: &str, failure: &Failure) -> PyResult<Value> {
    ensure_site_for(vm, from)?;
    let module_name = new_str(&mut vm.rt, specifier)?;
    match crate::import::import_module(vm, module_name) {
        Ok(module) => modules::exported(&mut vm.rt, module),
        Err(raised) => {
            if !vm.rt.pending_matches(objects::Exc::ModuleNotFoundError) {
                return Err(raised);
            }
            let exception = vm.rt.take_exception();
            let missing = name(&mut vm.rt, "name")
                .and_then(|key| objects::attribute::getattr_opt(&mut vm.rt, exception, key))
                .ok()
                .flatten()
                .and_then(Gc::<Str>::exact)
                .map(rust_text);
            let ours = missing.is_some_and(|missing| specifier == missing || specifier.starts_with(&format!("{missing}.")));
            if ours {
                Err(resolve_error(vm, specifier, from, ErrorKind::Import, failure))
            } else {
                Err(vm.rt.raise_value(exception))
            }
        }
    }
}

/// The directory a specifier imported from `from` resolves against.
pub(crate) fn referrer_dir(from: &str) -> String {
    let from = from.strip_prefix("file://").unwrap_or(from);
    if from.starts_with('/') {
        resolve::dirname(from).to_owned()
    } else {
        resolve::absolute(".")
    }
}

/// The module the resolved file `path` is, under the loader `with_type` names (else its
/// extension's).
fn load_file(vm: &mut VmThread, path: &str, with_type: Option<&str>) -> PyResult<Value> {
    let loader = match with_type {
        Some(kind) => Loader::named(kind).ok_or_else(|| {
            super::type_error(&mut vm.rt, format_args!("Unsupported import attribute type \"{kind}\""))
        })?,
        None => Loader::of_path(path).unwrap_or(Loader::File),
    };
    match loader {
        Loader::Code | Loader::Python => {
            let module = load_path(vm, Path::new(path))?;
            modules::exported(&mut vm.rt, module)
        }
        Loader::Sui => {
            let Some(hook) = super::sui_loader() else {
                return Err(super::type_error(&mut vm.rt, format_args!("No .sui loader registered for \"{path}\"")));
            };
            let env_val = hook(vm, Path::new(path))?;
            let env = Gc::<Dict>::exact(env_val).expect("sui loader dict");
            let mut keys = Vec::new();
            let mut cursor = 0;
            while let Some((k, _)) = dict::next_item(env, &mut cursor) {
                keys.push(k);
            }
            modules::synthetic(&mut vm.rt, env, path, &keys)
        }
        // Bun refuses this; x2 loads the addon through `require` and makes its exports the
        // default export.
        Loader::Napi => {
            let exports = require_from(vm, path)?;
            let env = dict::new(&mut vm.rt)?;
            let env = Gc::<Dict>::exact(env).expect("fresh dict");
            let default_key = name(&mut vm.rt, "default")?;
            dict::setitem(&mut vm.rt, env, default_key, exports)?;
            modules::synthetic(&mut vm.rt, env, path, &[default_key])
        }
        data => data_module(vm, path, data),
    }
}

/// `require(path)` through `internal:cjs`, for loaders that need Node's module system.
fn require_from(vm: &mut VmThread, path: &str) -> PyResult<Value> {
    let cjs = library::load(vm, "internal:cjs")?;
    let create = modules::export_of(&mut vm.rt, cjs, "createRequire")?;
    let file = new_str(&mut vm.rt, path)?;
    let require = call_this(&mut vm.rt, create, Value::UNDEFINED, &[file])?;
    call_this(&mut vm.rt, require, Value::UNDEFINED, &[file])
}

/// A Bun loader, as x2 runs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Loader {
    /// `js`, `jsx`, `ts`, `tsx`: module code.
    Code,
    /// x2's Python modules (`.py`).
    Python,
    /// `json`.
    Json,
    /// `jsonc`: JSON with comments and trailing commas.
    Jsonc,
    /// `toml`.
    Toml,
    /// `text`: the file's text.
    Text,
    /// `file`: the file's absolute path.
    File,
    /// `napi`: a Node-API addon.
    Napi,
    /// `.sui`: an x2 Single-File UI Component.
    Sui,
}

impl Loader {
    /// The loader a `type` attribute or `bunfig.toml` value names.
    pub(crate) fn named(kind: &str) -> Option<Self> {
        Some(match kind {
            "js" | "jsx" | "ts" | "tsx" => Self::Code,
            "json" => Self::Json,
            "jsonc" => Self::Jsonc,
            "toml" => Self::Toml,
            "text" => Self::Text,
            "file" => Self::File,
            "napi" => Self::Napi,
            "python" => Self::Python,
            "sui" => Self::Sui,
            _ => return None,
        })
    }

    /// The loader of a file by its extension: `bunfig.toml`'s `[loader]` mapping, else Bun's
    /// default; `None` for an extension Bun has no loader for.
    pub(crate) fn of_path(path: &str) -> Option<Self> {
        let base = path.rsplit('/').next().unwrap_or(path);
        let extension = base.rfind('.').map_or("", |dot| &base[dot..]);
        if let Some(mapped) = BUNFIG_LOADERS.get(extension) {
            return Self::named(mapped);
        }
        Some(match extension {
            ".js" | ".mjs" | ".cjs" | ".jsx" | ".ts" | ".mts" | ".cts" | ".tsx" => Self::Code,
            ".json" => Self::Json,
            ".jsonc" => Self::Jsonc,
            ".toml" => Self::Toml,
            ".txt" => Self::Text,
            ".node" => Self::Napi,
            ".py" => Self::Python,
            ".sui" => Self::Sui,
            _ => return None,
        })
    }

    /// The name `require` and `internal:cjs` know it by.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Code => "js",
            Self::Python => "python",
            Self::Json => "json",
            Self::Jsonc => "jsonc",
            Self::Toml => "toml",
            Self::Text => "text",
            Self::File => "file",
            Self::Napi => "napi",
            Self::Sui => "sui",
        }
    }
}

/// `bunfig.toml`'s `[loader]` table (extension → loader name), read once from the working
/// directory's `bunfig.toml`, as Bun reads its config at startup.
static BUNFIG_LOADERS: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| std::fs::read_to_string("bunfig.toml").map(|text| parse_loader_table(&text)).unwrap_or_default());

/// The string entries of the `[loader]` table of a `bunfig.toml` text, and of a top-level
/// inline table `loader = { ".md" = "text" }`.
fn parse_loader_table(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut in_table = false;
    for line in text.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_table = line.trim_start_matches('[').trim_end_matches(']').trim() == "loader";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        if in_table {
            if let (Some(key), Some(value)) = (toml_string(key), toml_string(value.trim())) {
                out.insert(key, value);
            }
        } else if key == "loader" {
            let inner = value.trim().trim_start_matches('{').trim_end_matches('}');
            for entry in inner.split(',') {
                if let Some((key, value)) = entry.split_once('=')
                    && let (Some(key), Some(value)) = (toml_string(key.trim()), toml_string(value.trim()))
                {
                    out.insert(key, value);
                }
            }
        }
    }
    out
}

/// A TOML key or string value: quoted (basic or literal) or bare.
fn toml_string(text: &str) -> Option<String> {
    for quote in ['"', '\''] {
        if let Some(inner) = text.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)) {
            return Some(inner.to_owned());
        }
    }
    (!text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .then(|| text.to_owned())
}

/// `line` without a `#` comment outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (index, c) in line.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), _) if c == open => quote = None,
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

/// The data modules loaded so far ([`DATA_MODULES`]), and the key of the data file `path`
/// under `loader` in it.
fn data_cache(vm: &mut VmThread, path: &str, loader: Loader) -> PyResult<(Gc<Dict>, Value)> {
    let cache = match Gc::<Dict>::exact(vm.state(&DATA_MODULES)) {
        Some(cache) => cache,
        None => {
            let value = dict::new(&mut vm.rt)?;
            vm.set_state(&DATA_MODULES, value);
            Gc::<Dict>::exact(value).expect("fresh dict")
        }
    };
    let key = new_str(&mut vm.rt, &format!("{path}\0{}", loader.name()))?;
    Ok((cache, key))
}

/// The namespace of the data file `path` under `loader`, created once.
fn data_module(vm: &mut VmThread, path: &str, loader: Loader) -> PyResult<Value> {
    let (cache, key) = data_cache(vm, path, loader)?;
    if let Some(namespace) = dict::lookup(&mut vm.rt, cache, key)? {
        return Ok(namespace);
    }
    let value = data_value(vm, path, loader)?;
    rooted(&mut vm.rt, 3, |rt, roots| {
        roots.set(0, key);
        roots.set(1, value);
        let env = dict::new(rt)?;
        roots.set(2, env);
        let env = Gc::<Dict>::exact(env).expect("fresh dict");
        let mut keys = Vec::new();
        let object_like = matches!(loader, Loader::Json | Loader::Jsonc | Loader::Toml)
            && Gc::<Dict>::downcast(value).is_some();
        if object_like {
            super::copy_enumerable(rt, value, |rt, key, property| {
                if key.is_str() {
                    let item = property.read(rt, value)?;
                    dict::setitem(rt, env, key, item)?;
                }
                Ok(())
            })?;
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(env, &mut cursor) {
                keys.push(key);
            }
        } else if loader != Loader::Text {
            let es_module = name(rt, "__esModule")?;
            dict::setitem(rt, env, es_module, Value::TRUE)?;
            keys.push(es_module);
        }
        let default_key = name(rt, "default")?;
        dict::setitem(rt, env, default_key, value)?;
        if !keys.iter().any(|&key| key == default_key) {
            keys.push(default_key);
        }
        let namespace = modules::synthetic(rt, env, path, &keys)?;
        dict::setitem(rt, cache, roots[0], namespace)?;
        Ok(namespace)
    })
}

/// The value the data loader `loader` makes of the file `path` (what `require` returns for
/// JSON, JSONC and TOML).
///
/// # Errors
/// An unreadable file; a parse error (`SyntaxError`).
pub(crate) fn data_value(vm: &mut VmThread, path: &str, loader: Loader) -> PyResult<Value> {
    if loader == Loader::File {
        return new_str(&mut vm.rt, path);
    }
    let text = std::fs::read(path)
        .map_err(|error| vm.rt.raise(objects::Exc::OSError, format_args!("{error}: {path}")))?;
    let text = String::from_utf8_lossy(&text);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match loader {
        Loader::Text => new_str(&mut vm.rt, text),
        Loader::Json => {
            let globals = vm.state(&JS_BUILTINS_KEY);
            let json_key = name(&mut vm.rt, "JSON")?;
            let json = super::ops_helpers::get_prop(&mut vm.rt, globals, json_key)?;
            let parse_key = name(&mut vm.rt, "parse")?;
            let parse = super::ops_helpers::get_prop(&mut vm.rt, json, parse_key)?;
            let source = new_str(&mut vm.rt, text)?;
            call_this(&mut vm.rt, parse, json, &[source])
        }
        Loader::Jsonc => tsconfig::decode_jsonc(&mut vm.rt, text),
        Loader::Toml => {
            let tomllib = new_str(&mut vm.rt, "tomllib")?;
            let tomllib = crate::import::import_module(vm, tomllib)?;
            let loads = name(&mut vm.rt, "loads")?;
            let loads = objects::attribute::getattr(&mut vm.rt, tomllib, loads)?;
            let source = new_str(&mut vm.rt, text)?;
            objects::call::call(&mut vm.rt, loads, &[source], Value::NONE)
        }
        Loader::Code | Loader::Python | Loader::Napi | Loader::File | Loader::Sui => unreachable!("not a data loader"),
    }
}


/// Bun's `ResolveMessage` for `specifier`, imported from `referrer`, that failed with
/// `failure`, raised as a thrown JS value.
pub(crate) fn resolve_error(vm: &mut VmThread, specifier: &str, referrer: &str, kind: ErrorKind, failure: &Failure) -> Raised {
    raise_resolve_error(vm, specifier, referrer, kind, failure, Value::UNDEFINED)
}

/// [`resolve_error`] with the `requireStack` of a failed `require` (a list, or `undefined`).
fn raise_resolve_error(
    vm: &mut VmThread,
    specifier: &str,
    referrer: &str,
    kind: ErrorKind,
    failure: &Failure,
    require_stack: Value,
) -> Raised {
    match build_resolve_error(vm, specifier, referrer, kind, failure, require_stack) {
        Ok(error) => match super::wrap_thrown_value(&mut vm.rt, error) {
            Ok(exception) => vm.rt.raise_value(exception),
            Err(raised) => raised,
        },
        Err(raised) => raised,
    }
}

fn build_resolve_error(
    vm: &mut VmThread,
    specifier: &str,
    referrer: &str,
    kind: ErrorKind,
    failure: &Failure,
    require_stack: Value,
) -> PyResult<Value> {
    let (message, code) = match (failure, kind) {
        (Failure::UnknownBuiltin, _) => (format!("No such built-in module: {specifier}"), "ERR_UNKNOWN_BUILTIN_MODULE"),
        (Failure::InvalidUrl(message), _) => ((*message).to_owned(), "ERR_INVALID_URL"),
        (_, ErrorKind::Require) => {
            let stack = Gc::<List>::exact(require_stack)
                .map(|stack| (0..list::len(stack)).filter_map(|index| list::item_at(stack, index)).filter_map(Gc::<Str>::exact).map(rust_text).collect::<Vec<_>>())
                .unwrap_or_else(|| vec![referrer.to_owned()]);
            let message = if stack.is_empty() {
                format!("Cannot find module '{specifier}'")
            } else {
                format!("Cannot find module '{specifier}'\nRequire stack:\n- {}", stack.join("\n- "))
            };
            (message, "MODULE_NOT_FOUND")
        }
        (Failure::ModuleNotFound, ErrorKind::Import) => {
            (format!("Cannot find module '{specifier}' imported from {referrer}"), "ERR_MODULE_NOT_FOUND")
        }
        (Failure::PackageNotFound(package), ErrorKind::Import) => {
            (format!("Cannot find package '{package}' imported from {referrer}"), "ERR_MODULE_NOT_FOUND")
        }
    };
    let import_kind = match kind {
        ErrorKind::Import => "import-statement",
        ErrorKind::Require => "require-call",
    };
    let module = library::load(vm, "internal:resolve-message")?;
    let create = modules::export_of(&mut vm.rt, module, "create")?;
    rooted(&mut vm.rt, 7, |rt, roots| {
        roots.set(5, create);
        roots.set(6, require_stack);
        for (index, text) in [message.as_str(), code, specifier, referrer, import_kind].into_iter().enumerate() {
            let value = new_str(rt, text)?;
            roots.set(index, value);
        }
        let fields = [roots[0], roots[1], roots[2], roots[3], roots[4], roots[6]];
        call_this(rt, roots[5], Value::UNDEFINED, &fields)
    })
}

// ---------------------------------------------------------------------------------------------
// `internal:modules` natives for `internal:cjs` and the `bun` namespace
// ---------------------------------------------------------------------------------------------

/// The filesystem resolver used by bun:test (including import versus require package
/// conditions). Mocks ask for a resolved identity; they must never execute a plugin.
pub(super) fn native_resolve(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(request), Some(dir)) = (Gc::<Str>::exact(args[0]), Gc::<Str>::exact(args[1])) else {
        return Err(super::type_error(rt, "resolve() needs a request and a directory"));
    };
    let request = super::borrowed_rust_text(&request);
    let dir = resolve::absolute(&super::borrowed_rust_text(&dir));
    let kind = if super::arg(args, 2) == Value::TRUE { Kind::Require } else { Kind::Import };
    match resolve::resolve(&request, || dir.clone(), kind) {
        Ok(Resolved::File(path)) => new_str(rt, &path),
        Ok(Resolved::Builtin(builtin)) => new_str(rt, builtin),
        Ok(Resolved::Internal(internal)) => new_str(rt, &internal),
        Ok(Resolved::Python(dotted)) => new_str(rt, &format!("py:{dotted}")),
        Err(Failure::ModuleNotFound | Failure::PackageNotFound(_)) => Ok(Value::NONE),
        Err(failure) => {
            let error_kind = if kind == Kind::Require { ErrorKind::Require } else { ErrorKind::Import };
            Err(resolve_error(vm_of(rt), &request, &dir, error_kind, &failure))
        }
    }
}

/// `resolveRequire(request, referrer, load)`: the canonical ID or `null` when not found.
/// For a `require` a plugin can instead return `[exports]`, even for an `undefined` export.
pub(super) fn native_resolve_require(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(request), Some(from)) = (Gc::<Str>::exact(args[0]), Gc::<Str>::exact(args[1])) else {
        return Err(super::type_error(rt, "resolve() needs a request and a referrer"));
    };
    let request = super::borrowed_rust_text(&request);
    let from = super::borrowed_rust_text(&from);
    let load = args[2] == Value::TRUE;
    let mode = if load { Request::Require } else { Request::ResolveRequire };
    match route(vm_of(rt), &request, &from, mode)? {
        Ok(Target::Loaded(value)) => list::from_slice(rt, &[value]),
        Ok(Target::Id(id) | Target::Standard(Resolved::File(id))) => new_str(rt, &id),
        Ok(Target::Standard(Resolved::Python(dotted))) => new_str(rt, &format!("py:{dotted}")),
        Ok(Target::Standard(_)) if !load => Ok(args[0]),
        Ok(Target::Standard(Resolved::Builtin(builtin))) => new_str(rt, builtin),
        Ok(Target::Standard(Resolved::Internal(id))) => new_str(rt, &id),
        Err(Failure::ModuleNotFound | Failure::PackageNotFound(_)) => Ok(Value::NONE),
        Err(failure) => Err(resolve_error(vm_of(rt), &request, &from, ErrorKind::Require, &failure)),
    }
}

/// `notFound(request, referrer, requireStack)`: the `ResolveMessage` a `require` of `request`
/// from `referrer` that did not resolve throws (built lazily, so `internal:cjs` does not load
/// `internal:resolve-message` until a request fails).
pub(super) fn native_not_found(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let request = Gc::<Str>::exact(super::arg(args, 0)).map(rust_text).unwrap_or_default();
    let referrer = Gc::<Str>::exact(super::arg(args, 1)).map(rust_text).unwrap_or_default();
    let stack = super::arg(args, 2);
    Err(raise_resolve_error(vm_of(rt), &request, &referrer, ErrorKind::Require, &Failure::ModuleNotFound, stack))
}

/// `resolveSync(specifier, from)` (`Bun.resolveSync`): the resolved path or builtin name;
/// `from` is a directory or a file. A failure throws `ResolveMessage`.
pub(crate) fn native_resolve_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let specifier = super::js_to_string(rt, super::arg(args, 0))?;
    let specifier = Gc::<Str>::exact(specifier).map(rust_text).unwrap_or_default();
    let from = super::js_to_string(rt, super::arg(args, 1))?;
    let from = Gc::<Str>::exact(from).map(rust_text).unwrap_or_default();
    let from = from.strip_prefix("file://").map_or_else(|| from.clone(), str::to_owned);
    let absolute = resolve::absolute(&from);
    let dir = if Path::new(&absolute).is_dir() { absolute } else { resolve::dirname(&absolute).to_owned() };
    match resolve::resolve(&specifier, || dir, Kind::Import) {
        Ok(Resolved::File(path)) => new_str(rt, &path),
        Ok(Resolved::Builtin(builtin)) => new_str(rt, builtin),
        Ok(Resolved::Internal(internal)) => new_str(rt, &internal),
        Ok(Resolved::Python(dotted)) => new_str(rt, &format!("py:{dotted}")),
        Err(failure) => Err(resolve_error(vm_of(rt), &specifier, &from, ErrorKind::Import, &failure)),
    }
}

/// `loader(filename)`: the name of the loader `require` uses for the file (`js` for an
/// extension Bun has no loader for).
pub(super) fn native_loader(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(filename) = Gc::<Str>::exact(super::arg(args, 0)) else {
        return Err(super::type_error(rt, "loader() needs a file name"));
    };
    let loader = Loader::of_path(&rust_text(filename)).unwrap_or(Loader::Code);
    new_str(rt, loader.name())
}

/// `loadData(filename, loader)`: what `require` returns for a data file: the namespace an
/// import already made of it (Bun keeps one module registry), else the parsed value for
/// `json`, `jsonc` and `toml` and the namespace for `text` and `file`.
pub(super) fn native_load_data(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(filename), Some(loader)) = (Gc::<Str>::exact(super::arg(args, 0)), Gc::<Str>::exact(super::arg(args, 1))) else {
        return Err(super::type_error(rt, "loadData() needs a file name and a loader"));
    };
    let filename = rust_text(filename);
    let Some(loader) = Loader::named(&rust_text(loader)) else {
        return Err(super::type_error(rt, "loadData() needs a data loader"));
    };
    let vm = vm_of(rt);
    match loader {
        Loader::Json | Loader::Jsonc | Loader::Toml => {
            let (cache, key) = data_cache(vm, &filename, loader)?;
            match dict::lookup(&mut vm.rt, cache, key)? {
                Some(namespace) => Ok(namespace),
                None => data_value(vm, &filename, loader),
            }
        }
        Loader::Text | Loader::File => data_module(vm, &filename, loader),
        Loader::Code | Loader::Python | Loader::Napi | Loader::Sui => Err(super::type_error(&mut vm.rt, "loadData() needs a data loader")),
    }
}

/// `builtinModules()`: a new array of Bun's builtin module names
/// (`require("module").builtinModules`, [`resolve::BUILTIN_MODULES`]).
pub(super) fn native_builtin_modules(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let names = resolve::BUILTIN_MODULES;
    let out = list::with_capacity(rt, names.len())?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for name in names {
            let text = new_str(rt, name)?;
            list::append(rt, out, text)?;
        }
        Ok(roots[0])
    })
}

/// `isBuiltin(name)`: Bun's `require("module").isBuiltin` ([`resolve::is_builtin`]).
pub(super) fn native_is_builtin(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(super::arg(args, 0)) else { return Ok(Value::FALSE) };
    Ok(Value::from_bool(resolve::is_builtin(&rust_text(text))))
}

#[cfg(test)]
mod tests {
    use super::parse_loader_table;

    #[test]
    fn bunfig_loader_table() {
        let table = parse_loader_table(
            "telemetry = false\n[install]\nexact = true\n\n[loader]\n\".md\" = \"text\" # docs\n'.py' = 'text'\n[test]\nroot = \".\"\n",
        );
        assert_eq!(table.get(".md").map(String::as_str), Some("text"));
        assert_eq!(table.get(".py").map(String::as_str), Some("text"));
        assert_eq!(table.len(), 2);
    }
}
