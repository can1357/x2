//! `tsconfig.json` / `jsconfig.json` module resolution, as Bun 1.4.4's resolver does it
//! (`src/resolver/tsconfig_json.rs` and the tsconfig parts of `src/resolver/resolver.rs`).
//!
//! - **Which config.** Every directory a module is loaded from or imports from is visited
//!   with all its ancestors, root first; each one's own `tsconfig.json` (else `jsconfig.json`)
//!   is loaded, and a directory's enclosing config is its own or its parent's. Configs are
//!   never merged across directories: the nearest one wins, even when it is empty or not
//!   valid JSONC (then nothing applies). Results are cached for the life of the process.
//! - **Parsing.** JSONC as Bun's tsconfig parser accepts it: comments, trailing commas,
//!   single-quoted strings, JavaScript number literals, anything after the root value. The
//!   first `extends`, `compilerOptions` and option key wins; in `paths` a repeated pattern
//!   replaces the earlier one's substitutions. `${configDir}` in `baseUrl` and substitutions
//!   is the directory of the file it is written in.
//! - **`extends`.** A string only (Bun ignores arrays), joined to the extending file's
//!   directory (no package lookup, no implied `.json`); ignored in a config under
//!   `node_modules`. A missing or broken base ends the chain. From the deepest base up, a
//!   config's `baseUrl` replaces the inherited one and its `paths` key (even `{}`) replaces
//!   the inherited `paths` with their base directory.
//! - **Matching a specifier** (bare, or absolute for `paths` only): an exact `paths` key, else
//!   the `*` key with the longest prefix (then longest suffix), each substitution in order,
//!   skipping declaration files (`.d.ts`, `.d.mts`, `.d.cts`); relative substitutions join
//!   the explicit `baseUrl`, else the directory of the config that defined `paths`. Then a
//!   bare specifier is looked up under `baseUrl`. Each candidate is probed as a file (Bun's
//!   extension order for `import` or `require`, then `.js`→`.ts` style rewrites) or a
//!   directory (`package.json` `module`/`main`/`jsnext:main` as Bun's runtime picks them,
//!   then `index`).
//! - **Diagnostics.** Bun's warnings (bad patterns, duplicate keys, unsupported options) and
//!   JSONC syntax errors, in Bun's text, queue until the host loop first goes idle
//!   ([`flush_diagnostics`]), which is when `bun run` prints its resolver log.
//!
//! Bun's builtin modules (Node's, `bun`, `bun:*` and its npm aliases such as `ws`) resolve
//! before any config, as do x2's `py:` modules.
//!
//! How every module's JSX compiles ([`jsx_options`]) comes from one config only, as in Bun's
//! runtime: the working directory's own (not an ancestor's, not the module's). Its `jsx`,
//! `jsxFactory`, `jsxFragmentFactory` and `jsxImportSource` are each inherited along
//! `extends` unless a config sets them (`merge_jsx`).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list;
use objects::Gc;
use objects::{NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use crate::state::VmThread;
use crate::traceback;

/// Which import is being resolved: it picks the extension order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// `import` statements and `import()`.
    Import,
    /// `require` and `require.resolve`.
    Require,
}

impl Kind {
    const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Import => &MODULE_EXTENSION_ORDER,
            Self::Require => &EXTENSION_ORDER,
        }
    }
}

/// Bun's `bundle_options_defaults::MODULE_EXTENSION_ORDER` (import statements, `import()`).
const MODULE_EXTENSION_ORDER: [&str; 9] = [".tsx", ".jsx", ".mts", ".ts", ".mjs", ".js", ".cts", ".cjs", ".json"];
/// Bun's `bundle_options_defaults::EXTENSION_ORDER` (`require`).
const EXTENSION_ORDER: [&str; 9] = [".tsx", ".ts", ".jsx", ".cts", ".cjs", ".js", ".mjs", ".mts", ".json"];
/// Bun's `MAIN_FIELD_EXTENSION_ORDER`, for a package's `"main"`.
const MAIN_FIELD_EXTENSION_ORDER: [&str; 7] = [".js", ".cjs", ".cts", ".tsx", ".ts", ".jsx", ".json"];
/// Bun's main fields for its own target, in order.
const MAIN_FIELDS: [&str; 3] = ["module", "main", "jsnext:main"];
/// The most configs an `extends` chain may hold (Bun's `BoundedArray<_, 64>`).
const MAX_CHAIN: usize = 64;

// ---------------------------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------------------------

/// Visits the directory of the module file `path`, which is being loaded.
pub(super) fn visit_file(path: &Path) {
    let Some(dir) = path.parent() else { return };
    let name = dir.to_string_lossy();
    if dir.is_absolute() {
        // The process-wide cache never invalidates. Repeated loads from the same directory
        // have no additional side effects, so they need not lock it again.
        LAST_VISITED_DIR.with(|last| {
            let mut last = last.borrow_mut();
            if last.as_str() != name.as_ref() {
                enclosing(&name);
                name.as_ref().clone_into(&mut last);
            }
        });
    } else {
        enclosing(&name);
    }
}

thread_local! {
    static LAST_VISITED_DIR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// How JSX compiles in every module, as Bun's runtime transpiler sets it at startup: the
/// JSX options of the working directory's own `tsconfig.json` (else `jsconfig.json`, with
/// what it extends) over Bun's defaults, in development unless `NODE_ENV` is `production`
/// or the config's `jsx` is `react-jsx` (`react-jsxdev` still yields to
/// `NODE_ENV=production`). Read once, at the first call.
pub(crate) fn jsx_options() -> &'static ts::JsxOptions {
    &module_jsx().options
}

/// [`jsx_options`]' [`ts::JsxOptions::fingerprint`], for code cache keys.
pub(crate) fn jsx_fingerprint() -> &'static [u8] {
    &module_jsx().fingerprint
}

/// The JSX options of every module and their fingerprint.
struct ModuleJsx {
    options: ts::JsxOptions,
    fingerprint: Box<[u8]>,
}

fn module_jsx() -> &'static ModuleJsx {
    static MODULE_JSX: OnceLock<ModuleJsx> = OnceLock::new();
    MODULE_JSX.get_or_init(|| {
        let cwd =
            std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        let config = {
            let mut guard = lock(&CACHE);
            let cache = guard.get_or_insert_with(|| Cache { dirs: HashMap::new(), files: HashMap::new() });
            ["tsconfig.json", "jsconfig.json"]
                .iter()
                .map(|name| join(&cwd, name))
                .find(|path| is_file(path))
                .and_then(|file| cache.load(&file))
        };
        let mut options = ts::JsxOptions::default();
        let mut development = None;
        if let Some(TsConfig { jsx, .. }) = config {
            if let Some(factory) = jsx.factory {
                options.factory = factory;
            }
            if let Some(fragment) = jsx.fragment {
                options.fragment = fragment;
            }
            if let Some(source) = jsx.import_source {
                options.import_source = source;
            }
            if let Some(runtime) = jsx.runtime {
                options.runtime = runtime;
            }
            development = jsx.development;
        }
        let production = std::env::var_os("NODE_ENV").is_some_and(|value| value == "production");
        options.development = development.unwrap_or(true) && !production;
        let fingerprint = options.fingerprint().into_boxed_slice();
        ModuleJsx { options, fingerprint }
    })
}

/// Writes the queued diagnostics to `sys.stderr`, separated by blank lines, as Bun prints
/// its resolver log when a program's event loop first goes idle.
pub(super) fn flush_diagnostics(vm: &mut VmThread) {
    if !DIAGNOSTICS_PENDING.load(Ordering::Acquire) {
        return;
    }
    let pending = {
        let mut queue = lock(&DIAGNOSTICS);
        let pending = std::mem::take(&mut *queue);
        DIAGNOSTICS_PENDING.store(false, Ordering::Release);
        pending
    };
    if !pending.is_empty() {
        traceback::write_to_sys_stderr(vm, &pending.join("\n"));
    }
}

/// Whether diagnostics are queued and printed; `bun test` never prints them.
static DIAGNOSTICS_ENABLED: AtomicBool = AtomicBool::new(true);

/// A fast check for the usual idle loop with nothing to print. Updated with the queue locked.
static DIAGNOSTICS_PENDING: AtomicBool = AtomicBool::new(false);

/// Queues rendered diagnostics unless they are switched off.
fn queue_diagnostics(messages: impl IntoIterator<Item = String>) {
    if !DIAGNOSTICS_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let mut queue = lock(&DIAGNOSTICS);
    if DIAGNOSTICS_ENABLED.load(Ordering::Relaxed) {
        queue.extend(messages);
        DIAGNOSTICS_PENDING.store(!queue.is_empty(), Ordering::Release);
    }
}

/// `internal:modules`'s `setTsconfigDiagnostics(enabled)`: with `false` (anything but
/// `true`), drops the queued diagnostics and every later one, as `bun test` does.
pub(super) fn set_diagnostics(_: &mut Rt, _: Value, enabled: Value) -> PyResult<Value> {
    set_diagnostics_typed(enabled == Value::TRUE);
    Ok(Value::UNDEFINED)
}

/// `setTsconfigDiagnostics` writes the process-wide switch and empties the queue.
pub(super) static SET_DIAGNOSTICS_SIG: NativeSig = NativeSig {
    entry: set_diagnostics_typed as *const (),
    thread: false,
    args: &[SigArg::Bool],
    ret: SigRet::Void,
    effects: SigEffects::WRITES,
};

/// The typed entry of `setTsconfigDiagnostics`.
extern "C" fn set_diagnostics_typed(enabled: bool) {
    let mut queue = lock(&DIAGNOSTICS);
    DIAGNOSTICS_ENABLED.store(enabled, Ordering::Relaxed);
    if !enabled {
        queue.clear();
        DIAGNOSTICS_PENDING.store(false, Ordering::Release);
    }
}

/// The file `spec`, imported from the absolute directory `dir`, names through the enclosing
/// config, if it is a specifier a config can map and a mapping or `baseUrl` lookup finds it
/// (the shared resolver's tsconfig step, [`super::resolve`]). Visits `dir` either way (see
/// the module docs).
pub(super) fn resolve_in(dir: &str, spec: &str, kind: Kind) -> Option<String> {
    let config = enclosing(dir);
    if is_relative(spec) || spec.is_empty() || is_builtin(spec) {
        return None;
    }
    let config = config?;
    let found = if spec.starts_with('/') {
        if config.paths.is_empty() {
            return None;
        }
        config.match_paths(spec, kind)
    } else {
        let mapped = if config.paths.is_empty() { None } else { config.match_paths(spec, kind) };
        mapped.or_else(|| {
            (!config.base_url.is_empty())
                .then(|| load_as_file_or_directory(&join(&config.base_url, spec), kind))
                .flatten()
        })
    }?;
    Some(fs::canonicalize(&found).map_or(found, |path| path.to_string_lossy().into_owned()))
}

/// `./x`, `../x`, `.` and `..`: never a config's business.
fn is_relative(spec: &str) -> bool {
    spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")
}

/// Whether `spec` is a builtin module for Bun or x2, resolved before any config.
fn is_builtin(spec: &str) -> bool {
    spec.starts_with("bun:")
        || spec.starts_with("node:")
        || spec.starts_with("internal:")
        || spec.starts_with("py:")
        || super::resolve::builtin(spec).is_some()
}

// ---------------------------------------------------------------------------------------------
// The per-directory cache
// ---------------------------------------------------------------------------------------------

/// The process-wide cache: each visited directory's enclosing config, and each parsed config
/// file (`None`: unreadable or not valid JSONC).
struct Cache {
    dirs: HashMap<String, Option<Arc<TsConfig>>>,
    files: HashMap<String, Option<Arc<ConfigFile>>>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Rendered diagnostics waiting for [`flush_diagnostics`].
static DIAGNOSTICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The enclosing config of the directory `dir`, visiting it and its ancestors.
fn enclosing(dir: &str) -> Option<Arc<TsConfig>> {
    let mut guard = lock(&CACHE);
    let cache = guard.get_or_insert_with(|| Cache { dirs: HashMap::new(), files: HashMap::new() });
    if let Some(found) = cache.dirs.get(dir) {
        return found.clone();
    }
    let canonical = fs::canonicalize(dir).map_or_else(|_| absolute(dir), |path| path.to_string_lossy().into_owned());
    let found = cache.enclosing_canonical(&canonical);
    cache.dirs.insert(dir.to_owned(), found.clone());
    found
}

impl Cache {
    /// The enclosing config of the canonical directory `dir`: the uncached ancestors are
    /// visited root first, as Bun builds a directory's info after its parent's.
    fn enclosing_canonical(&mut self, dir: &str) -> Option<Arc<TsConfig>> {
        let mut pending = Vec::new();
        let mut inherited = None;
        let mut current = dir.to_owned();
        loop {
            if let Some(found) = self.dirs.get(&current) {
                inherited = found.clone();
                break;
            }
            let parent = parent_dir(&current).map(str::to_owned);
            pending.push(current);
            match parent {
                Some(parent) => current = parent,
                None => break,
            }
        }
        for dir in pending.into_iter().rev() {
            let own = ["tsconfig.json", "jsconfig.json"].iter().map(|name| join(&dir, name)).find(|path| is_file(path));
            if let Some(file) = own {
                inherited = self.load(&file).map(Arc::new);
            }
            self.dirs.insert(dir, inherited.clone());
        }
        inherited
    }

    /// The config file at `path` with what it inherits through `extends` (`load_tsconfig`).
    fn load(&mut self, path: &str) -> Option<TsConfig> {
        let mut chain = vec![self.parse(path)?];
        loop {
            let current = chain.last().expect("the chain starts with the config itself");
            if current.extends.is_empty() {
                break;
            }
            let target = join(dirname(&current.abs_path), &current.extends);
            let Some(parent) = self.parse(&target) else { break };
            if chain.len() == MAX_CHAIN {
                return None;
            }
            chain.push(parent);
        }
        let deepest = chain.pop().expect("the chain is not empty");
        let mut merged = TsConfig {
            base_url: deepest.base_url.clone(),
            base_url_for_paths: deepest.base_url_for_paths.clone(),
            paths: deepest.paths.clone(),
            jsx: deepest.jsx.clone(),
        };
        while let Some(config) = chain.pop() {
            merged.jsx = config.jsx.over(&merged.jsx);
            if !config.base_url.is_empty() {
                merged.base_url.clone_from(&config.base_url);
            }
            if config.paths_defined {
                merged.paths.clone_from(&config.paths);
                merged.base_url_for_paths.clone_from(&config.base_url_for_paths);
            }
        }
        Some(merged)
    }

    /// The config file at `path`, parsed once; its diagnostics are queued when it is parsed.
    fn parse(&mut self, path: &str) -> Option<Arc<ConfigFile>> {
        if let Some(found) = self.files.get(path) {
            return found.clone();
        }
        let parsed = ConfigFile::read(path).map(Arc::new);
        self.files.insert(path.to_owned(), parsed.clone());
        parsed
    }
}

// ---------------------------------------------------------------------------------------------
// Config files
// ---------------------------------------------------------------------------------------------

/// One parsed config file (Bun's `TSConfigJSON` before the `extends` merge).
struct ConfigFile {
    abs_path: String,
    extends: String,
    /// Absolute `compilerOptions.baseUrl`, or empty.
    base_url: String,
    /// The directory relative substitutions join without an explicit `baseUrl`: `baseUrl`,
    /// else the file's directory. Meaningful when `paths` is not empty.
    base_url_for_paths: String,
    /// Whether the file has a `compilerOptions.paths` object (even an empty one).
    paths_defined: bool,
    paths: Vec<(String, Vec<String>)>,
    jsx: JsxConfig,
}

/// A directory's effective config: the merge of a config file and those it extends.
struct TsConfig {
    base_url: String,
    base_url_for_paths: String,
    paths: Vec<(String, Vec<String>)>,
    jsx: JsxConfig,
}

/// The JSX compiler options a config sets; `None` is unset (Bun's `JsxFieldSet`).
#[derive(Clone, Default)]
struct JsxConfig {
    /// `jsxFactory`, when every part is an identifier.
    factory: Option<Vec<Box<str>>>,
    /// `jsxFragmentFactory`, when every part is an identifier.
    fragment: Option<Vec<Box<str>>>,
    /// `jsxImportSource`.
    import_source: Option<Box<str>>,
    /// `jsx` (in any ASCII case): `react`/`classic`, `react-jsx`/`react-jsxdev`/`automatic`;
    /// `preserve` and anything else is unset, as Bun does not support it.
    runtime: Option<ts::JsxRuntime>,
    /// `jsx`'s development mode: `react-jsx` off, `react-jsxdev` on.
    development: Option<bool>,
}

impl JsxConfig {
    /// `merge_jsx`: the options `self` sets, else `base`'s.
    fn over(&self, base: &Self) -> Self {
        Self {
            factory: self.factory.clone().or_else(|| base.factory.clone()),
            fragment: self.fragment.clone().or_else(|| base.fragment.clone()),
            import_source: self.import_source.clone().or_else(|| base.import_source.clone()),
            runtime: self.runtime.or(base.runtime),
            development: self.development.or(base.development),
        }
    }

    /// The JSX options of a config's `compilerOptions` (`options`, where the first
    /// occurrence of a key counts); invalid factories are reported in `diags`.
    fn from_options(options: &[Property], diags: &mut Vec<Diag>) -> Self {
        let first = |key: &str| options.iter().find(|prop| prop.key == key);
        let mut member = |key: &str| {
            let prop = first(key)?;
            let Json::Str(text) = &prop.value else { return None };
            jsx_member_expression(text, prop.loc, diags)
        };
        let factory = member("jsxFactory");
        let fragment = member("jsxFragmentFactory");
        let mut jsx = Self { factory, fragment, ..Self::default() };
        if let Some(Json::Str(name)) = first("jsx").map(|prop| &prop.value)
            && let Some((runtime, development)) = ts::JsxOptions::runtime_named(&name.to_ascii_lowercase())
        {
            jsx.runtime = Some(runtime);
            jsx.development = development;
        }
        if let Some(Json::Str(source)) = first("jsxImportSource").map(|prop| &prop.value) {
            jsx.import_source = Some(source.as_str().into());
        }
        jsx
    }
}

impl ConfigFile {
    /// Reads and parses the config file at `path`, queueing its diagnostics.
    fn read(path: &str) -> Option<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if !matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory)
                    && let Some(name) = error.raw_os_error().and_then(errno_name)
                {
                    let quoted = json_quote(path);
                    queue_diagnostics([format!("error: Cannot read file {quoted}: {name}\n")]);
                }
                return None;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if text.is_empty() {
            return None;
        }
        let in_node_modules = path.contains("/node_modules/");
        let mut diags = Vec::new();
        let parsed = parse_jsonc(text, !in_node_modules, &mut diags);
        let result = parsed.map(|root| Self::from_json(path, &root, in_node_modules, &mut diags));
        queue_diagnostics(diags.iter().map(|diag| diag.render(path, text)));
        result
    }

    /// `TSConfigJSON::parse` followed by `parse_tsconfig`'s absolute paths.
    fn from_json(path: &str, root: &Json, in_node_modules: bool, diags: &mut Vec<Diag>) -> Self {
        let dir = dirname(path);
        let mut file = Self {
            abs_path: path.to_owned(),
            extends: String::new(),
            base_url: String::new(),
            base_url_for_paths: String::new(),
            paths_defined: false,
            paths: Vec::new(),
            jsx: JsxConfig::default(),
        };
        if !in_node_modules && let Some(Json::Str(extends)) = root.property("extends") {
            file.extends.clone_from(extends);
        }
        let Some(Json::Object(options)) = root.property("compilerOptions") else {
            return file;
        };
        let first = |key: &str| options.iter().find(|prop| prop.key == key);
        let mut has_base_url = false;
        if let Some(Json::Str(base_url)) = first("baseUrl").map(|prop| &prop.value) {
            file.base_url = replace_config_dir(base_url, dir);
            has_base_url = true;
        }
        file.jsx = JsxConfig::from_options(options, diags);
        if let Some(prop) = first("importsNotUsedAsValues")
            && let Json::Str(value) = &prop.value
            && !matches!(value.as_str(), "preserve" | "error" | "remove")
        {
            diags.push(Diag::warn(prop.loc, format!("Invalid value \"{value}\" for \"importsNotUsedAsValues\"")));
        }
        if !in_node_modules
            && let Some(prop) = first("moduleSuffixes")
            && let Json::Array(items) = &prop.value
            && items.iter().any(|item| matches!(&item.value, Json::Str(text) if !text.is_empty()))
        {
            diags.push(Diag::warn(prop.loc, "moduleSuffixes is not supported yet".into()));
        }
        if let Some(Json::Object(paths)) = first("paths").map(|prop| &prop.value) {
            file.paths_defined = true;
            for prop in paths {
                if !valid_pattern(&prop.key, prop.loc, diags) {
                    continue;
                }
                let Json::Array(items) = &prop.value else {
                    diags.push(Diag::warn(
                        prop.loc,
                        format!("Substitutions for pattern \"{}\" should be an array", prop.key),
                    ));
                    continue;
                };
                let mut values = Vec::new();
                for item in items {
                    if let Json::Str(value) = &item.value {
                        let value = replace_config_dir(value, dir);
                        if valid_pattern(&value, item.loc, diags)
                            && (has_base_url || valid_no_base_url_pattern(&value, item.loc, diags))
                        {
                            values.push(value);
                        }
                    }
                }
                if values.is_empty() {
                    continue;
                }
                match file.paths.iter_mut().find(|(key, _)| *key == prop.key) {
                    Some((_, existing)) => *existing = values,
                    None => file.paths.push((prop.key.clone(), values)),
                }
            }
        }
        if !file.base_url.is_empty() && !file.base_url.starts_with('/') {
            file.base_url = join(dir, &file.base_url);
        }
        if !file.paths.is_empty() {
            file.base_url_for_paths =
                if file.base_url.is_empty() { normalize(dir) } else { normalize(&file.base_url) };
        }
        file
    }
}

/// `${configDir}` replaced by the directory of the config file.
fn replace_config_dir(text: &str, dir: &str) -> String {
    text.replace("${configDir}", dir)
}

/// At most one `*` (`is_valid_tsconfig_path_pattern`).
fn valid_pattern(text: &str, loc: usize, diags: &mut Vec<Diag>) -> bool {
    if text.bytes().filter(|&b| b == b'*').count() > 1 {
        diags.push(Diag::warn(loc, format!("Invalid pattern \"{text}\", must have at most one \"*\" character")));
        return false;
    }
    true
}

/// A substitution without `baseUrl` must be relative or absolute
/// (`is_valid_tsconfig_path_no_base_url_pattern`).
fn valid_no_base_url_pattern(text: &str, loc: usize, diags: &mut Vec<Diag>) -> bool {
    let b = text.as_bytes();
    let sep = |c: u8| c == b'/' || c == b'\\';
    match b.len() {
        0 => return false,
        1 => return b[0] == b'.',
        2 => return b[0] == b'.' && (b[1] == b'.' || sep(b[1])),
        _ => {}
    }
    if (b[0] == b'.' && (sep(b[1]) || (b[1] == b'.' && sep(b[2]))))
        || (b[1] == b':' && sep(b[2]) && b[0].is_ascii_alphabetic())
        || sep(b[0])
    {
        return true;
    }
    diags.push(Diag::warn(
        loc,
        format!(
            "Non-relative path \"{text}\" is not allowed when \"baseUrl\" is not set (did you forget a leading \"./\"?)"
        ),
    ));
    false
}

/// The parts of a `"React.createElement"`-style JSX factory (`parse_member_expression_for_jsx`):
/// every `.`-separated part must be an identifier, else it is reported and ignored.
fn jsx_member_expression(text: &str, loc: usize, diags: &mut Vec<Diag>) -> Option<Vec<Box<str>>> {
    if text.is_empty() {
        return None;
    }
    let mut parts = text.split('.').filter(|part| !part.is_empty()).peekable();
    let invalid = if parts.peek().is_none() { Some(text) } else { parts.find(|part| !is_identifier(part)) };
    if let Some(invalid) = invalid {
        diags.push(Diag::warn(loc, format!("Invalid JSX member expression: \"{invalid}\"")));
        return None;
    }
    ts::JsxOptions::member_parts(text)
}

/// A JavaScript identifier name.
fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c == '$' || c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '$' || c == '_' || c == '\u{200c}' || c == '\u{200d}' || c.is_alphanumeric())
}

/// The symbolic name of an errno Bun's messages show.
fn errno_name(code: i32) -> Option<&'static str> {
    Some(match code {
        libc_errno::EPERM => "EPERM",
        libc_errno::EIO => "EIO",
        libc_errno::EACCES => "EACCES",
        libc_errno::ENOTDIR => "ENOTDIR",
        libc_errno::EMFILE => "EMFILE",
        libc_errno::ELOOP => "ELOOP",
        libc_errno::ENAMETOOLONG => "ENAMETOOLONG",
        _ => return None,
    })
}

/// The errno values [`errno_name`] knows, per platform.
mod libc_errno {
    pub const EPERM: i32 = 1;
    pub const EIO: i32 = 5;
    pub const EACCES: i32 = 13;
    pub const ENOTDIR: i32 = 20;
    pub const EMFILE: i32 = 24;
    #[cfg(target_os = "linux")]
    pub const ELOOP: i32 = 40;
    #[cfg(not(target_os = "linux"))]
    pub const ELOOP: i32 = 62;
    #[cfg(target_os = "linux")]
    pub const ENAMETOOLONG: i32 = 36;
    #[cfg(not(target_os = "linux"))]
    pub const ENAMETOOLONG: i32 = 63;
}

/// `text` as a JSON string literal (`bun_core::fmt::quote`).
fn json_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------------------------
// Matching and probing
// ---------------------------------------------------------------------------------------------

impl TsConfig {
    /// `match_tsconfig_paths`: the file the `paths` substitutions find for `path`.
    fn match_paths(&self, path: &str, kind: Kind) -> Option<String> {
        let base = if self.base_url.is_empty() { &self.base_url_for_paths } else { &self.base_url };
        for (key, substitutions) in &self.paths {
            if key != path {
                continue;
            }
            for substitution in substitutions {
                if is_declaration_file(substitution) {
                    continue;
                }
                let candidate =
                    if substitution.starts_with('/') { normalize(substitution) } else { join(base, substitution) };
                if let Some(found) = load_as_file_or_directory(&candidate, kind) {
                    return Some(found);
                }
            }
        }
        let mut best: Option<(&str, &str, &[String])> = None;
        for (key, substitutions) in &self.paths {
            let Some(star) = key.find('*') else { continue };
            let (prefix, suffix) = (&key[..star], &key[star + 1..]);
            let longer = best.is_none_or(|(best_prefix, best_suffix, _)| {
                prefix.len() > best_prefix.len()
                    || (prefix.len() == best_prefix.len() && suffix.len() > best_suffix.len())
            });
            if path.len() >= prefix.len() + suffix.len() && path.starts_with(prefix) && path.ends_with(suffix) && longer
            {
                best = Some((prefix, suffix, substitutions.as_slice()));
            }
        }
        let (prefix, suffix, substitutions) = best?;
        let matched = &path[prefix.len()..path.len() - suffix.len()];
        for substitution in substitutions {
            if is_declaration_file(substitution) {
                continue;
            }
            let substituted = match substitution.find('*') {
                Some(star) => format!("{}{matched}{}", &substitution[..star], &substitution[star + 1..]),
                None => substitution.clone(),
            };
            let candidate = if substitution.starts_with('/') {
                normalize(&substituted)
            } else {
                join(base, substituted.trim_start_matches(['/', '\\']))
            };
            if let Some(found) = load_as_file_or_directory(&candidate, kind) {
                return Some(found);
            }
        }
        None
    }
}

/// A substitution naming a declaration file is for type checking only.
fn is_declaration_file(path: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"].iter().any(|ext| {
        path.len() >= ext.len()
            && path.is_char_boundary(path.len() - ext.len())
            && path[path.len() - ext.len()..].eq_ignore_ascii_case(ext)
    })
}

/// `load_as_file_or_directory`: `path` as a file, else as a package or index directory.
fn load_as_file_or_directory(path: &str, kind: Kind) -> Option<String> {
    if let Some(found) = load_as_file(path, kind.extensions()) {
        return Some(found);
    }
    if !is_dir(path) {
        return None;
    }
    let fields = main_fields(path);
    for key in MAIN_FIELDS {
        let Some(value) = fields.iter().find(|(field, _)| *field == key).map(|(_, value)| value) else {
            continue;
        };
        let order: &[&str] = if key == "main" { &MAIN_FIELD_EXTENSION_ORDER } else { kind.extensions() };
        let Some(found) = load_from_main_field(path, value, order) else { continue };
        if key == "module" || key == "jsnext:main" {
            // Bun's runtime does not prefer the module field: when "main" (or, without
            // one, an index file) also loads, that is the result.
            let main = fields.iter().find(|(field, _)| *field == "main").map(|(_, value)| value);
            let auto = match main {
                Some(main) => load_from_main_field(path, main, &MAIN_FIELD_EXTENSION_ORDER),
                None => load_as_index(path, &MAIN_FIELD_EXTENSION_ORDER),
            };
            if auto.is_some() {
                return auto;
            }
        }
        return Some(found);
    }
    load_as_index(path, kind.extensions())
}

/// `load_as_file`: `path` itself, with each extension, then TypeScript's rewrites of a
/// JavaScript extension.
fn load_as_file(path: &str, extensions: &[&str]) -> Option<String> {
    if !is_dir(dirname(path)) {
        return None;
    }
    if is_file(path) {
        return Some(path.to_owned());
    }
    for extension in extensions {
        let candidate = format!("{path}{extension}");
        if is_file(&candidate) {
            return Some(candidate);
        }
    }
    let base = basename(path);
    let dot = base.rfind('.')?;
    let extension = &base[dot..];
    let in_node_modules = path.contains("/node_modules/");
    let rewrites: &[&str] = match extension {
        ".js" | ".jsx" => &[".ts", ".tsx", ".mts"],
        ".mjs" if !in_node_modules => &[".mts"],
        ".cjs" if !in_node_modules => &[".cts"],
        _ => &[],
    };
    let stem = &path[..path.len() - extension.len()];
    rewrites.iter().map(|rewrite| format!("{stem}{rewrite}")).find(|candidate| is_file(candidate))
}

/// `load_as_index`: `dir/index` with each extension.
fn load_as_index(dir: &str, extensions: &[&str]) -> Option<String> {
    extensions.iter().map(|extension| format!("{dir}/index{extension}")).find(|candidate| is_file(candidate))
}

/// `load_from_main_field`: the package field's path as a file, else as an index directory.
fn load_from_main_field(dir: &str, field: &str, extensions: &[&str]) -> Option<String> {
    let path = join(dir, field);
    load_as_file(&path, extensions).or_else(|| if is_dir(&path) { load_as_index(&path, extensions) } else { None })
}

/// The non-empty string main fields of `dir/package.json`.
fn main_fields(dir: &str) -> Vec<(&'static str, String)> {
    let Ok(bytes) = fs::read(join(dir, "package.json")) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Some(root) = parse_jsonc(text, false, &mut Vec::new()) else {
        return Vec::new();
    };
    MAIN_FIELDS
        .iter()
        .filter_map(|&key| match root.property(key) {
            Some(Json::Str(value)) if !value.is_empty() => Some((key, value.clone())),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------------

fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn is_dir(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// `path` made absolute against the working directory and normalized.
fn absolute(path: &str) -> String {
    if path.starts_with('/') {
        return normalize(path);
    }
    let cwd = std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
    join(&cwd, path)
}

/// `base` joined with `path` (an absolute `path` replaces it), normalized.
fn join(base: &str, path: &str) -> String {
    if path.starts_with('/') { normalize(path) } else { normalize(&format!("{base}/{path}")) }
}

/// An absolute path with `.`, `..`, empty segments and a trailing separator removed.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let mut out = String::with_capacity(path.len());
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// The directory of an absolute normalized path (`/` for a top-level entry).
fn dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(index) => &path[..index],
    }
}

/// The last segment of a path.
fn basename(path: &str) -> &str {
    path.rfind('/').map_or(path, |index| &path[index + 1..])
}

/// The parent of an absolute normalized directory, `None` at the root.
fn parent_dir(dir: &str) -> Option<&str> {
    (dir != "/").then(|| dirname(dir))
}

// ---------------------------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Error,
    Warn,
}

/// One message of Bun's log for a config file.
struct Diag {
    level: Level,
    /// Byte offset in the file's text (past the end means its last character).
    offset: usize,
    message: String,
}

impl Diag {
    const fn warn(offset: usize, message: String) -> Self {
        Self { level: Level::Warn, offset, message }
    }

    const fn error(offset: usize, message: String) -> Self {
        Self { level: Level::Error, offset, message }
    }

    /// Bun's log text: the source line with a caret (unless the line is blank), the
    /// message, and the location; columns count characters.
    fn render(&self, path: &str, text: &str) -> String {
        let mut offset = self.offset.min(text.len().saturating_sub(1));
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
        let line = text[..offset].matches('\n').count() + 1;
        let line_end = text[line_start..].find('\n').map_or(text.len(), |index| line_start + index);
        let line_text = text[line_start..line_end].trim_end_matches('\r');
        let column = text[line_start..offset].chars().count() + 1;
        let mut out = String::new();
        if !line_text.trim().is_empty() {
            let prefix = format!("{line} | ");
            out.push_str(&prefix);
            out.push_str(line_text);
            out.push('\n');
            out.push_str(&" ".repeat(prefix.len() + column - 1));
            out.push_str("^\n");
        }
        let (label, pad) = match self.level {
            Level::Error => ("error", "    "),
            Level::Warn => ("warn", "   "),
        };
        out.push_str(&format!("{label}: {}\n{pad}at {path}:{line}:{column}\n", self.message));
        out
    }
}

// ---------------------------------------------------------------------------------------------
// JSONC, as Bun's tsconfig parser reads it
// ---------------------------------------------------------------------------------------------

/// A JSONC value with source locations for config diagnostics.
enum Json {
    Object(Vec<Property>),
    Array(Vec<Item>),
    Str(String),
    Number { start: usize, end: usize, negative: bool },
    Bool(bool),
    Null,
}

struct Property {
    key: String,
    /// Offset of the key's opening quote.
    loc: usize,
    value: Json,
}

struct Item {
    /// Offset of the item's first character.
    loc: usize,
    value: Json,
}

impl Json {
    /// The first property `key` of an object.
    fn property(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(props) => props.iter().find(|prop| prop.key == key).map(|prop| &prop.value),
            _ => None,
        }
    }
}

/// A syntax error: where, the length of the token it is about, and the message.
struct Failure {
    offset: usize,
    len: usize,
    message: String,
}

/// Parses `text` (a byte-order mark already removed), pushing warnings and at most one
/// error into `diags`; `None` when the text is not valid. Bun first indexes the whole text,
/// which reports a `/` that starts no comment and an unterminated block comment anywhere in
/// it; such an error wins unless the parse failed strictly before it.
fn parse_jsonc(text: &str, warn_duplicates: bool, diags: &mut Vec<Diag>) -> Option<Json> {
    let index_error = scan_index_error(text.as_bytes());
    let limit = index_error.map_or(text.len(), |(pos, _)| pos);
    let mut parser = Parser { src: text.as_bytes(), text, pos: 0, depth: 0, limit, warn_duplicates, diags };
    let parsed = parser.value().map(|(_, value)| value);
    match (parsed, index_error) {
        (Err(failure), Some((pos, _))) if failure.offset + failure.len.max(1) <= pos => {
            diags.push(Diag::error(failure.offset, failure.message));
            None
        }
        (_, Some((pos, unterminated_comment))) => {
            diags.push(if unterminated_comment {
                Diag::error(text.len(), "Expected \"*/\" to terminate multi-line comment".into())
            } else {
                Diag::error(pos + 1, "Unsupported syntax: Operators are not allowed in JSON".into())
            });
            None
        }
        (Err(failure), None) => {
            diags.push(Diag::error(failure.offset, failure.message));
            None
        }
        (Ok(value), None) => Some(value),
    }
}

/// Materializes a Bun JSONC document with the same grammar used for tsconfig files.
pub(super) fn decode_jsonc(rt: &mut Rt, text: &str) -> PyResult<Value> {
    let mut diagnostics = Vec::new();
    let value = parse_jsonc(text, false, &mut diagnostics).ok_or_else(|| {
        let message = diagnostics.last().map_or("Unexpected end of input", |diag| diag.message.as_str());
        let message = if message == "Unexpected end of file" { "Unexpected end of input" } else { message };
        super::syntax_error(rt, format_args!("JSONC Parse error: {message}"))
    })?;
    materialize(rt, text, &value)
}

fn materialize(rt: &mut Rt, text: &str, value: &Json) -> PyResult<Value> {
    match value {
        Json::Null => Ok(Value::NONE),
        Json::Bool(b) => Ok(Value::from_bool(*b)),
        Json::Str(s) => super::new_str(rt, s),
        Json::Number { start, end, negative } => {
            let token = &text[*start..*end];
            let token = if token.contains('_') { Cow::Owned(token.replace('_', "")) } else { Cow::Borrowed(token) };
            let n = if token.len() > 1 && token.starts_with('0') && token.bytes().all(|b| matches!(b, b'0'..=b'7')) {
                token.bytes().fold(0.0, |n, b| n * 8.0 + f64::from(b - b'0'))
            } else {
                super::ops_helpers::string_to_number(&token)
            };
            Ok(super::number_value(if *negative { -n } else { n }))
        }
        Json::Array(items) => rooted(rt, 1, |rt, roots| {
            let out = list::with_capacity(rt, items.len())?;
            roots.set(0, out.value(rt));
            for item in items {
                let v = materialize(rt, text, &item.value)?;
                list::append(rt, out, v)?;
            }
            Ok(roots[0])
        }),
        Json::Object(props) => rooted(rt, 2, |rt, roots| {
            let out = dict::new(rt)?;
            roots.set(0, out);
            let target = Gc::<Dict>::exact(out).expect("fresh dict");
            for prop in props {
                let key = super::new_str(rt, &prop.key)?;
                roots.set(1, key);
                let v = materialize(rt, text, &prop.value)?;
                super::properties::define_data(rt, target, key, v)?;
            }
            Ok(out)
        }),
    }
}

/// The first offset Bun's structural indexer rejects, and whether it starts an
/// unterminated block comment (else it is a `/` that starts no comment).
fn scan_index_error(src: &[u8]) -> Option<(usize, bool)> {
    let mut i = 0;
    while i < src.len() {
        match src[i] {
            quote @ (b'"' | b'\'') => {
                i += 1;
                while i < src.len() && src[i] != quote {
                    i += if src[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'/' => match src.get(i + 1) {
                Some(b'/') => {
                    i += 2;
                    while i < src.len() && !matches!(src[i], b'\n' | b'\r') && !is_line_separator(src, i) {
                        i += 1;
                    }
                }
                Some(b'*') => {
                    let start = i;
                    i += 2;
                    loop {
                        if i + 1 >= src.len() {
                            return Some((start, true));
                        }
                        if src[i] == b'*' && src[i + 1] == b'/' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => return Some((i, false)),
            },
            _ => i += 1,
        }
    }
    None
}

/// U+2028 or U+2029 at `i`.
fn is_line_separator(src: &[u8], i: usize) -> bool {
    src.len() >= i + 3 && src[i] == 0xe2 && src[i + 1] == 0x80 && matches!(src[i + 2], 0xa8 | 0xa9)
}

/// Whitespace other than space, tab, CR and LF that JavaScript skips.
fn is_exotic_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}'
            | '\u{3000}' | '\u{feff}'
    )
}

/// The message for a JavaScript punctuator where a JSON value should be.
fn punctuator_message(c: u8) -> Option<&'static str> {
    Some(match c {
        b'#' => "Private identifiers are not allowed in JSON",
        b';' => "Semicolons are not allowed in JSON",
        b'@' => "Decorators are not allowed in JSON",
        b'~' => "~ is not allowed in JSON",
        b'%' | b'&' | b'|' | b'^' | b'+' | b'=' | b'<' | b'>' | b'!' | b'`' => "Operators are not allowed in JSON",
        _ => return None,
    })
}

const fn is_structural(c: u8) -> bool {
    matches!(c, b'{' | b'}' | b'[' | b']' | b',' | b':')
}

const fn is_ascii_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

struct Parser<'a, 'd> {
    src: &'a [u8],
    text: &'a str,
    pos: usize,
    depth: usize,
    /// Where the index error (if any) cut the text: the parse sees the end of the file there.
    limit: usize,
    warn_duplicates: bool,
    diags: &'d mut Vec<Diag>,
}

impl Parser<'_, '_> {
    const fn at_end(&self) -> bool {
        self.pos >= self.limit
    }

    /// Skips whitespace and comments.
    fn skip_space(&mut self) {
        while self.pos < self.limit {
            let c = self.src[self.pos];
            if is_ascii_space(c) {
                self.pos += 1;
            } else if c == b'/' && self.src.get(self.pos + 1) == Some(&b'/') {
                while self.pos < self.limit
                    && !matches!(self.src[self.pos], b'\n' | b'\r')
                    && !is_line_separator(self.src, self.pos)
                {
                    self.pos += 1;
                }
            } else if c == b'/' && self.src.get(self.pos + 1) == Some(&b'*') {
                let close = self.text[self.pos + 2..].find("*/").map_or(self.limit, |index| self.pos + 2 + index + 2);
                self.pos = close.min(self.limit);
            } else if c >= 0x80
                && let Some(ch) = self.text[self.pos..].chars().next()
                && is_exotic_whitespace(ch)
            {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    /// The end of the token at `p` for messages: a quoted string through its closing quote
    /// (else its quote), a structural character, else the run up to whitespace or structure.
    fn token_end(&self, p: usize) -> usize {
        let c = self.src[p];
        if c == b'"' || c == b'\'' {
            let mut i = p + 1;
            while i < self.src.len() && self.src[i] != c {
                i += if self.src[i] == b'\\' { 2 } else { 1 };
            }
            return if i < self.src.len() { i + 1 } else { p + 1 };
        }
        if is_structural(c) {
            return p + 1;
        }
        let mut i = p;
        while i < self.src.len()
            && !is_ascii_space(self.src[i])
            && !is_structural(self.src[i])
            && !matches!(self.src[i], b'"' | b'\'' | b'/')
        {
            i += 1;
        }
        i.max(p + 1)
    }

    fn token(&self, p: usize) -> &str {
        let mut end = self.token_end(p);
        while !self.text.is_char_boundary(end) {
            end += 1;
        }
        &self.text[p..end]
    }

    fn unexpected(&self, p: usize) -> Failure {
        if p >= self.limit {
            return Failure { offset: self.src.len(), len: 0, message: "Unexpected end of file".into() };
        }
        let token = self.token(p);
        Failure { offset: p, len: token.len(), message: format!("Unexpected {token}") }
    }

    fn expected(&self, p: usize, what: &str) -> Failure {
        if p >= self.limit {
            return Failure {
                offset: self.src.len(),
                len: 0,
                message: format!("Expected {what} but found end of file"),
            };
        }
        let token = self.token(p);
        Failure { offset: p, len: token.len(), message: format!("Expected {what} but found \"{token}\"") }
    }

    fn syntax_error(offset: usize) -> Failure {
        Failure { offset, len: 1, message: "Syntax Error".into() }
    }

    /// A value, with the offset it starts at.
    fn value(&mut self) -> Result<(usize, Json), Failure> {
        self.skip_space();
        let p = self.pos;
        if self.at_end() {
            return Err(self.unexpected(p));
        }
        let value = match self.src[p] {
            b'{' | b'[' => {
                if self.depth >= 256 {
                    return Err(Failure { offset: p, len: 1, message: "JSON nesting too deep".into() });
                }
                self.depth += 1;
                let value = if self.src[p] == b'{' { self.object()? } else { self.array()? };
                self.depth -= 1;
                value
            }
            b'"' | b'\'' => Json::Str(self.string()?),
            b'-' => {
                let start = if self.token_end(p) == p + 1 {
                    self.pos = p + 1;
                    self.skip_space();
                    let q = self.pos;
                    if self.at_end() || !(self.src[q].is_ascii_digit() || self.src[q] == b'.') {
                        return Err(self.expected(q, "number"));
                    }
                    q
                } else if self.src[p + 1].is_ascii_digit() || self.src[p + 1] == b'.' {
                    p + 1
                } else {
                    return Err(self.expected(p, "number"));
                };
                self.number(start)?;
                Json::Number { start, end: self.pos, negative: true }
            }
            b'0'..=b'9' | b'.' => {
                self.number(p)?;
                Json::Number { start: p, end: self.pos, negative: false }
            }
            c => {
                if let Some(message) = punctuator_message(c) {
                    return Err(Failure {
                        offset: p + 1,
                        len: 0,
                        message: format!("Unsupported syntax: {message}"),
                    });
                }
                let end = self.token_end(p);
                if !is_structural(c) && matches!(&self.text[p..end], "true" | "false" | "null") {
                    self.pos = end;
                    match &self.text[p..end] {
                        "true" => Json::Bool(true),
                        "false" => Json::Bool(false),
                        _ => Json::Null,
                    }
                } else {
                    return Err(self.unexpected(p));
                }
            }
        };
        Ok((p, value))
    }

    fn object(&mut self) -> Result<Json, Failure> {
        self.pos += 1;
        let mut props: Vec<Property> = Vec::new();
        self.skip_space();
        if self.at_end() {
            return Err(self.expected(self.pos, "\"}\""));
        }
        if self.src[self.pos] == b'}' {
            self.pos += 1;
            return Ok(Json::Object(props));
        }
        loop {
            if self.at_end() || !matches!(self.src[self.pos], b'"' | b'\'') {
                return Err(self.expected(self.pos, "string"));
            }
            let loc = self.pos;
            let key = self.string()?;
            if self.warn_duplicates && props.iter().any(|prop| prop.key == key) {
                self.diags.push(Diag::warn(loc, format!("Duplicate key \"{key}\" in object literal")));
            }
            self.skip_space();
            if self.at_end() || self.src[self.pos] != b':' {
                return Err(self.expected(self.pos, "\":\""));
            }
            self.pos += 1;
            let (_, value) = self.value()?;
            props.push(Property { key, loc, value });
            self.skip_space();
            if self.at_end() {
                return Err(self.expected(self.pos, "\"}\""));
            }
            match self.src[self.pos] {
                b',' => {
                    self.pos += 1;
                    self.skip_space();
                    if !self.at_end() && self.src[self.pos] == b'}' {
                        self.pos += 1;
                        return Ok(Json::Object(props));
                    }
                }
                b'}' => {
                    self.pos += 1;
                    return Ok(Json::Object(props));
                }
                _ => return Err(self.expected(self.pos, "\",\"")),
            }
        }
    }

    fn array(&mut self) -> Result<Json, Failure> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_space();
        if self.at_end() {
            return Err(self.expected(self.pos, "\"]\""));
        }
        if self.src[self.pos] == b']' {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            let (loc, value) = self.value()?;
            items.push(Item { loc, value });
            self.skip_space();
            if self.at_end() {
                return Err(self.expected(self.pos, "\"]\""));
            }
            match self.src[self.pos] {
                b',' => {
                    self.pos += 1;
                    self.skip_space();
                    if !self.at_end() && self.src[self.pos] == b']' {
                        self.pos += 1;
                        return Ok(Json::Array(items));
                    }
                }
                b']' => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(self.expected(self.pos, "\",\"")),
            }
        }
    }

    /// A string in double or single quotes, with JSON's escapes plus `\v` and `\xHH`.
    fn string(&mut self) -> Result<String, Failure> {
        let start = self.pos;
        let quote = self.src[start];
        let mut out = String::new();
        let mut i = start + 1;
        let unterminated = || Failure { offset: start, len: 1, message: "Unterminated string literal".into() };
        loop {
            let Some(&c) = self.src.get(i) else { return Err(unterminated()) };
            match c {
                _ if c == quote => {
                    self.pos = i + 1;
                    return Ok(out);
                }
                b'\n' | b'\r' => return Err(unterminated()),
                0..=0x1f => return Err(Self::syntax_error(start)),
                b'\\' => {
                    let escape = self.src.get(i + 1).copied();
                    i += 2;
                    match escape {
                        Some(b'"') => out.push('"'),
                        Some(b'\\') => out.push('\\'),
                        Some(b'/') => out.push('/'),
                        Some(b'b') => out.push('\u{8}'),
                        Some(b'f') => out.push('\u{c}'),
                        Some(b'n') => out.push('\n'),
                        Some(b'r') => out.push('\r'),
                        Some(b't') => out.push('\t'),
                        Some(b'v') => out.push('\u{b}'),
                        Some(b'x') => {
                            let code = self.hex(i, 2).ok_or_else(|| Self::syntax_error(start))?;
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            i += 2;
                        }
                        Some(b'u') => {
                            let mut code = self.hex(i, 4).ok_or_else(|| Self::syntax_error(start))?;
                            i += 4;
                            if (0xd800..0xdc00).contains(&code)
                                && self.src.get(i) == Some(&b'\\')
                                && self.src.get(i + 1) == Some(&b'u')
                                && let Some(low) = self.hex(i + 2, 4)
                                && (0xdc00..0xe000).contains(&low)
                            {
                                code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                                i += 6;
                            }
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(Self::syntax_error(start)),
                    }
                }
                _ => {
                    let ch = self.text[i..].chars().next().expect("a character starts here");
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
    }

    /// The value of `count` hex digits at `i`.
    fn hex(&self, i: usize, count: usize) -> Option<u32> {
        let digits = self.src.get(i..i + count)?;
        digits.iter().try_fold(0, |acc, &d| Some(acc * 16 + char::from(d).to_digit(16)?))
    }

    /// A JavaScript number literal at `p` filling its whole token: a lexer error, or a
    /// literal directly followed by an identifier character (a BigInt `n`, `1x`), is a
    /// "Syntax Error"; any other leftover makes the token unexpected.
    fn number(&mut self, p: usize) -> Result<(), Failure> {
        let end = self.token_end(p);
        let token = &self.src[p..end];
        let length = number_length(token).map_err(|at| Self::syntax_error(p + at))?;
        if length < token.len() {
            let next = token[length];
            if next.is_ascii_alphanumeric() || matches!(next, b'_' | b'$') || next >= 0x80 {
                return Err(Self::syntax_error(p + length));
            }
            return Err(self.unexpected(p));
        }
        self.pos = end;
        Ok(())
    }
}

/// The length of the JavaScript numeric literal (without sign) at the start of `s`, or the
/// offset of the lexer error.
fn number_length(s: &[u8]) -> Result<usize, usize> {
    /// Digits accepted by `is_digit`, with `_` only between two digits; the end and whether
    /// any digit was read, or `Err` for a misplaced separator.
    fn digits(s: &[u8], mut i: usize, is_digit: impl Fn(u8) -> bool) -> Result<(usize, bool), usize> {
        let mut any = false;
        while i < s.len() {
            if is_digit(s[i]) {
                any = true;
                i += 1;
            } else if s[i] == b'_' {
                if !any || !s.get(i + 1).is_some_and(|&c| is_digit(c)) || s[i - 1] == b'_' {
                    return Err(0);
                }
                i += 1;
            } else {
                break;
            }
        }
        Ok((i, any))
    }
    if s.len() >= 2 && s[0] == b'0' {
        let radix: Option<fn(u8) -> bool> = match s[1] {
            b'x' | b'X' => Some(|c: u8| c.is_ascii_hexdigit()),
            b'o' | b'O' => Some(|c: u8| (b'0'..=b'7').contains(&c)),
            b'b' | b'B' => Some(|c: u8| c == b'0' || c == b'1'),
            _ => None,
        };
        if let Some(is_digit) = radix {
            let (end, any) = digits(s, 2, is_digit)?;
            return if any { Ok(end) } else { Err(0) };
        }
        if s[1] == b'_' {
            return Err(0);
        }
        if s[1].is_ascii_digit() {
            let mut i = 1;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
            }
            if s.get(i) == Some(&b'_') {
                return Err(0);
            }
            if s[1..i].iter().all(|&c| c < b'8') {
                return Ok(i);
            }
            return fraction_and_exponent(s, i, true);
        }
    }
    let (end, any) = digits(s, 0, |c| c.is_ascii_digit())?;
    fraction_and_exponent(s, end, any)
}

/// The rest of a decimal literal after its integer digits (`any`: there were some).
fn fraction_and_exponent(s: &[u8], mut i: usize, mut any: bool) -> Result<usize, usize> {
    let decimal = |s: &[u8], i: usize| -> Result<(usize, bool), usize> {
        let mut j = i;
        let mut seen = false;
        while j < s.len() {
            if s[j].is_ascii_digit() {
                seen = true;
                j += 1;
            } else if s[j] == b'_' && seen && s.get(j + 1).is_some_and(u8::is_ascii_digit) {
                j += 1;
            } else if s[j] == b'_' {
                return Err(0);
            } else {
                break;
            }
        }
        Ok((j, seen))
    };
    if s.get(i) == Some(&b'.') {
        let (end, seen) = decimal(s, i + 1)?;
        any |= seen;
        i = end;
    }
    if !any {
        return Err(0);
    }
    if matches!(s.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(s.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let (end, seen) = decimal(s, j)?;
        if !seen {
            return Err(0);
        }
        i = end;
    }
    Ok(i)
}
