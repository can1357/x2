//! Module resolution as Bun 1.4.4's runtime resolver does it (`src/resolver/resolver.rs`,
//! `src/resolver/package_json.rs` and `src/resolve_builtins/HardcodedModule.rs` at the tag).
//!
//! One resolver serves every consumer: static and dynamic `import`, `require` and
//! `require.resolve` (`internal:cjs`), `import.meta.resolve`/`resolveSync` and
//! `Bun.resolveSync` ([`natives`]). Given a specifier, the directory it is resolved from and
//! the [`Kind`] of request, it answers with a [`Resolved`] module or a [`Failure`]:
//!
//! - **Builtins first.** Bun's alias table for its own target ([`builtin`]): Node's modules
//!   with and without `node:`, `bun`, `bun:*`, the npm packages Bun replaces (`ws`,
//!   `undici`, …), and while `bun test` runs, `@jest/globals` and `vitest` (Bun's runtime
//!   has no `bun:<node module>` names: `bun:fs` does not resolve). x2's `x2:` builtins,
//!   `py:` modules and `internal:` library modules resolve to themselves.
//! - **Paths.** `file:` URLs, absolute and relative specifiers are probed as a file (exact,
//!   then each extension of the request kind's order, then TypeScript's `.js` → `.ts`
//!   rewrites), then as a directory (`package.json` main fields, then `index`), and last as
//!   one of x2's Python modules (`<path>.py`, `<path>/__init__.py`).
//! - **Package imports.** `#name` through the nearest `package.json` `imports`.
//! - **Bare specifiers.** The enclosing `tsconfig.json` `paths`/`baseUrl` ([`super::tsconfig`]),
//!   the package's own name (self-reference through `exports`), then every `node_modules`
//!   folder from the directory up. A package with `exports` resolves only through them,
//!   under the conditions `bun`, `node`, `import` or `require`, and `default`; one without
//!   is probed as a path. After local lookup, `NODE_PATH` is searched. Without enclosing
//!   `node_modules`, the read-only Bun package cache can supply an installed release selected
//!   by the registry manifest, package dependency range, and configured minimum release age.
//! - **Main fields.** `module`, `main`, `jsnext:main` in that order, but where `module` (or
//!   `jsnext:main`) and `main` (or an implicit `index`) both resolve, the runtime takes `main`
//!   (Bun's `auto_main` without `prefer_module_field`).
//!
//! Every file result is canonical (symlinks resolved), which is what makes a workspace
//! package linked into `node_modules` one module. `package.json` files are parsed once per
//! directory snapshot. As in Bun, a miss retries once with fresh snapshots of the directories
//! searched. Successful filesystem resolutions stick for the process, like Node’s path cache.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use fast_hash::FastMap;
use std::sync::atomic::{AtomicBool, Ordering};

use super::dirs::Probes;
use super::library;

mod cache;

/// What a request is for: it picks the extension order and the `import`/`require` condition.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// `import` declarations, `import()`, `import.meta.resolve`, `Bun.resolveSync`.
    Import,
    /// `require` and `require.resolve`.
    Require,
}

impl Kind {
    /// Bun's `MODULE_EXTENSION_ORDER` (imports) or `EXTENSION_ORDER` (`require`, which also
    /// finds an extensionless Node-API addon).
    const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Import => &[".tsx", ".jsx", ".mts", ".ts", ".mjs", ".js", ".cts", ".cjs", ".json"],
            Self::Require => &[".tsx", ".ts", ".jsx", ".cts", ".cjs", ".js", ".mjs", ".mts", ".json", ".node"],
        }
    }

    /// The `package.json` conditions this kind matches besides `default`.
    const fn conditions(self) -> &'static [&'static str] {
        match self {
            Self::Import => &["bun", "node", "import"],
            Self::Require => &["bun", "node", "require"],
        }
    }
}

/// The build targets' distinct package conditions and main fields.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BuildTarget { Browser, Node, Bun }

#[derive(Clone, Copy)]
struct Request<'a> {
    kind: Kind,
    build: Option<(BuildTarget, &'a str)>,
}

impl Request<'_> {
    const fn extensions(self) -> &'static [&'static str] { self.kind.extensions() }

    fn condition(self, name: &str) -> bool {
        if name == "default" { return true; }
        if let Some((target, extra)) = self.build {
            if extra.split('\0').any(|condition| !condition.is_empty() && condition == name) { return true; }
            match name {
                "import" => self.kind == Kind::Import,
                "require" => self.kind == Kind::Require,
                "browser" | "module" => target == BuildTarget::Browser,
                "node" => target != BuildTarget::Browser,
                "bun" => target == BuildTarget::Bun,
                _ => false,
            }
        } else { self.kind.conditions().contains(&name) }
    }

    const fn main_fields(self) -> &'static [&'static str] {
        match self.build {
            Some((BuildTarget::Browser, _)) => &["browser", "module", "main"],
            Some((BuildTarget::Node, _)) => &["main", "module"],
            Some((BuildTarget::Bun, _)) => &["module", "main", "jsnext:main"],
            None => &MAIN_FIELDS,
        }
    }
}

/// Bun's `MAIN_FIELD_EXTENSION_ORDER`, for the file a package's `"main"` names.
const MAIN_FIELD_EXTENSIONS: &[&str] = &[".js", ".cjs", ".cts", ".tsx", ".ts", ".jsx", ".json"];
/// The main fields of Bun's own target, in order.
const MAIN_FIELDS: [&str; 3] = ["module", "main", "jsnext:main"];

/// A resolved module.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Resolved {
    /// A builtin module, by its canonical name (`node:fs`, `bun`, `bun:test`, `ws`).
    Builtin(&'static str),
    /// One of x2's `internal:` library modules, by specifier.
    Internal(String),
    /// A Python module (`py:name`), by dotted name.
    Python(String),
    /// A file, by its canonical absolute path.
    File(String),
}

/// Why a specifier did not resolve.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Failure {
    /// A path (relative, absolute or `file:`) that names no file.
    ModuleNotFound,
    /// A bare specifier whose package (named here) has no folder, or whose subpath does not
    /// resolve.
    PackageNotFound(String),
    /// `node:<name>` for a name that is no builtin.
    UnknownBuiltin,
    /// A `file:` URL that is not a valid path, or a `data:` URL.
    InvalidUrl(&'static str),
}

/// One entry of Bun's alias table: the specifier, what it names, and whether only Node's
/// list (also `require("module").builtinModules`) has it.
struct Alias {
    key: &'static str,
    path: &'static str,
}

const fn alias(key: &'static str, path: &'static str) -> Alias {
    Alias { key, path }
}

/// Node's modules for both of Bun's targets (`COMMON_ALIAS_KVS`), with and without `node:`.
const COMMON_ALIASES: &[Alias] = &[
    alias("node:assert", "node:assert"),
    alias("node:assert/strict", "node:assert/strict"),
    alias("node:async_hooks", "node:async_hooks"),
    alias("node:buffer", "node:buffer"),
    alias("node:child_process", "node:child_process"),
    alias("node:cluster", "node:cluster"),
    alias("node:console", "node:console"),
    alias("node:constants", "node:constants"),
    alias("node:crypto", "node:crypto"),
    alias("node:dgram", "node:dgram"),
    alias("node:diagnostics_channel", "node:diagnostics_channel"),
    alias("node:dns", "node:dns"),
    alias("node:dns/promises", "node:dns/promises"),
    alias("node:domain", "node:domain"),
    alias("node:events", "node:events"),
    alias("node:fs", "node:fs"),
    alias("node:fs/promises", "node:fs/promises"),
    alias("node:http", "node:http"),
    alias("node:http2", "node:http2"),
    alias("node:https", "node:https"),
    alias("node:inspector", "node:inspector"),
    alias("node:inspector/promises", "node:inspector/promises"),
    alias("node:module", "node:module"),
    alias("node:net", "node:net"),
    alias("node:os", "node:os"),
    alias("node:path", "node:path"),
    alias("node:path/posix", "node:path/posix"),
    alias("node:path/win32", "node:path/win32"),
    alias("node:perf_hooks", "node:perf_hooks"),
    alias("node:process", "node:process"),
    alias("node:punycode", "node:punycode"),
    alias("node:querystring", "node:querystring"),
    alias("node:readline", "node:readline"),
    alias("node:readline/promises", "node:readline/promises"),
    alias("node:repl", "node:repl"),
    alias("node:stream", "node:stream"),
    alias("node:stream/consumers", "node:stream/consumers"),
    alias("node:stream/promises", "node:stream/promises"),
    alias("node:stream/web", "node:stream/web"),
    alias("node:string_decoder", "node:string_decoder"),
    alias("node:timers", "node:timers"),
    alias("node:timers/promises", "node:timers/promises"),
    alias("node:tls", "node:tls"),
    alias("node:trace_events", "node:trace_events"),
    alias("node:tty", "node:tty"),
    alias("node:url", "node:url"),
    alias("node:util", "node:util"),
    alias("node:util/types", "node:util/types"),
    alias("node:v8", "node:v8"),
    alias("node:vm", "node:vm"),
    alias("node:wasi", "node:wasi"),
    alias("node:worker_threads", "node:worker_threads"),
    alias("node:zlib", "node:zlib"),
    // Newer Node builtins resolve only with the prefix.
    alias("node:sqlite", "node:sqlite"),
    alias("node:test", "node:test"),
    alias("node:quic", "node:quic"),
    alias("assert", "node:assert"),
    alias("assert/strict", "node:assert/strict"),
    alias("async_hooks", "node:async_hooks"),
    alias("buffer", "node:buffer"),
    alias("child_process", "node:child_process"),
    alias("cluster", "node:cluster"),
    alias("console", "node:console"),
    alias("constants", "node:constants"),
    alias("crypto", "node:crypto"),
    alias("dgram", "node:dgram"),
    alias("diagnostics_channel", "node:diagnostics_channel"),
    alias("dns", "node:dns"),
    alias("dns/promises", "node:dns/promises"),
    alias("domain", "node:domain"),
    alias("events", "node:events"),
    alias("fs", "node:fs"),
    alias("fs/promises", "node:fs/promises"),
    alias("http", "node:http"),
    alias("http2", "node:http2"),
    alias("https", "node:https"),
    alias("inspector", "node:inspector"),
    alias("inspector/promises", "node:inspector/promises"),
    alias("module", "node:module"),
    alias("net", "node:net"),
    alias("os", "node:os"),
    alias("path", "node:path"),
    alias("path/posix", "node:path/posix"),
    alias("path/win32", "node:path/win32"),
    alias("perf_hooks", "node:perf_hooks"),
    alias("process", "node:process"),
    alias("punycode", "node:punycode"),
    alias("querystring", "node:querystring"),
    alias("readline", "node:readline"),
    alias("readline/promises", "node:readline/promises"),
    alias("repl", "node:repl"),
    alias("stream", "node:stream"),
    alias("stream/consumers", "node:stream/consumers"),
    alias("stream/promises", "node:stream/promises"),
    alias("stream/web", "node:stream/web"),
    alias("string_decoder", "node:string_decoder"),
    alias("timers", "node:timers"),
    alias("timers/promises", "node:timers/promises"),
    alias("tls", "node:tls"),
    alias("trace_events", "node:trace_events"),
    alias("tty", "node:tty"),
    alias("url", "node:url"),
    alias("util", "node:util"),
    alias("util/types", "node:util/types"),
    alias("v8", "node:v8"),
    alias("vm", "node:vm"),
    alias("wasi", "node:wasi"),
    alias("worker_threads", "node:worker_threads"),
    alias("zlib", "node:zlib"),
    alias("node:_http_agent", "node:_http_agent"),
    alias("node:_http_client", "node:_http_client"),
    alias("node:_http_common", "node:_http_common"),
    alias("node:_http_incoming", "node:_http_incoming"),
    alias("node:_http_outgoing", "node:_http_outgoing"),
    alias("node:_http_server", "node:_http_server"),
    alias("_http_agent", "node:_http_agent"),
    alias("_http_client", "node:_http_client"),
    alias("_http_common", "node:_http_common"),
    alias("_http_incoming", "node:_http_incoming"),
    alias("_http_outgoing", "node:_http_outgoing"),
    alias("_http_server", "node:_http_server"),
    // `sys` is a deprecated alias for `util`.
    alias("sys", "node:util"),
    alias("node:sys", "node:util"),
    alias("node:_stream_duplex", "node:_stream_duplex"),
    alias("node:_stream_passthrough", "node:_stream_passthrough"),
    alias("node:_stream_readable", "node:_stream_readable"),
    alias("node:_stream_transform", "node:_stream_transform"),
    alias("node:_stream_wrap", "node:_stream_wrap"),
    alias("node:_stream_writable", "node:_stream_writable"),
    alias("node:_tls_wrap", "node:_tls_wrap"),
    alias("node:_tls_common", "node:_tls_common"),
    alias("_stream_duplex", "node:_stream_duplex"),
    alias("_stream_passthrough", "node:_stream_passthrough"),
    alias("_stream_readable", "node:_stream_readable"),
    alias("_stream_transform", "node:_stream_transform"),
    alias("_stream_wrap", "node:_stream_wrap"),
    alias("_stream_writable", "node:_stream_writable"),
    alias("_tls_wrap", "node:_tls_wrap"),
    alias("_tls_common", "node:_tls_common"),
];

/// The Bun target's additions (`BUN_EXTRA_ALIAS_KVS`).
const BUN_ALIASES: &[Alias] = &[
    alias("bun", "bun"),
    alias("bun:test", "bun:test"),
    alias("bun:bake", "bun:bake"),
    alias("bun:ffi", "bun:ffi"),
    alias("bun:jsc", "bun:jsc"),
    alias("bun:main", "bun:main"),
    alias("bun:sqlite", "bun:sqlite"),
    alias("bun:wrap", "bun:wrap"),
    alias("bun:internal-for-testing", "bun:internal-for-testing"),
    alias("internal/cluster/round_robin_handle", "internal:cluster/RoundRobinHandle"),
    alias("internal/repl", "internal/repl"),
    alias("internal/repl/await", "internal/repl/await"),
    alias("internal/repl/history", "internal/repl/history"),
    alias("internal/util/inspect", "internal/util/inspect"),
    alias("internal/test/binding", "internal/test/binding"),
    alias("ffi", "bun:ffi"),
    // Third-party packages Bun overrides.
    alias("@vercel/fetch", "@vercel/fetch"),
    alias("isomorphic-fetch", "isomorphic-fetch"),
    alias("node-fetch", "node-fetch"),
    alias("undici", "undici"),
    alias("utf-8-validate", "utf-8-validate"),
    alias("ws", "ws"),
    alias("ws/lib/websocket", "ws"),
    // Polyfills Bun forces to native.
    alias("abort-controller", "abort-controller"),
    alias("abort-controller/polyfill", "abort-controller"),
    // To force Next.js not to use bundled dependencies.
    alias("next/dist/compiled/ws", "ws"),
    alias("next/dist/compiled/node-fetch", "node-fetch"),
    alias("next/dist/compiled/undici", "undici"),
];

/// x2's own public builtins, separate from Bun's compatibility lists.
const X2_ALIASES: &[Alias] = &[
    alias("x2:jit", "x2:jit"),
    alias("x2:code", "x2:code"),
    alias("x2:ui", "x2:ui"),
];

/// `bun test`'s additions (`BUN_TEST_EXTRA_ALIAS_KVS`), active while the runner says so
/// ([`super::bun_test_native::bun_test_aliases`]).
const BUN_TEST_ALIASES: &[Alias] = &[alias("@jest/globals", "bun:test"), alias("vitest", "bun:test")];

// Unlike the always-on aliases, Bun omits these from module.builtinModules and isBuiltin.
static STREAM_ITER: AtomicBool = AtomicBool::new(false);
const ITER_ALIASES: &[Alias] = &[
    alias("stream/iter", "node:stream/iter"),
    alias("node:stream/iter", "node:stream/iter"),
    alias("zlib/iter", "node:zlib/iter"),
    alias("node:zlib/iter", "node:zlib/iter"),
];

/// Enable Bun's experimental stream modules in all realms, including workers.
pub(crate) fn enable_stream_iter() {
    STREAM_ITER.store(true, Ordering::Relaxed);
}

/// The builtin module `specifier` names, if any (x2's own and Bun's `Alias::get`).
pub(crate) fn builtin(specifier: &str) -> Option<&'static str> {
    let find = |table: &[Alias]| table.iter().find(|entry| entry.key == specifier).map(|entry| entry.path);
    if specifier.starts_with("x2:") {
        return find(X2_ALIASES);
    }
    find(COMMON_ALIASES)
        .or_else(|| find(BUN_ALIASES))
        .or_else(|| STREAM_ITER.load(Ordering::Relaxed).then(|| find(ITER_ALIASES)).flatten())
        .or_else(|| super::bun_test_native::bun_test_aliases().then(|| find(BUN_TEST_ALIASES)).flatten())
}

/// Bun 1.4.4's `require("module").builtinModules`, in its order: Node's modules without
/// `node:` (but `node:sqlite`), Bun's own and the npm packages it replaces (`undici`, `ws`).
pub(crate) const BUILTIN_MODULES: &[&str] = &[
    "_http_agent", "_http_client", "_http_common", "_http_incoming", "_http_outgoing",
    "_http_server", "_stream_duplex", "_stream_passthrough", "_stream_readable",
    "_stream_transform", "_stream_wrap", "_stream_writable", "_tls_common", "_tls_wrap", "assert",
    "assert/strict", "async_hooks", "buffer", "bun:ffi", "bun:jsc", "bun:sqlite", "bun:test",
    "bun", "child_process", "cluster", "console", "constants", "crypto", "dgram",
    "diagnostics_channel", "dns", "dns/promises", "domain", "events", "fs", "fs/promises", "http",
    "http2", "https", "inspector", "inspector/promises", "module", "net", "node:sqlite", "os",
    "path", "path/posix", "path/win32", "perf_hooks", "process", "punycode", "querystring",
    "readline", "readline/promises", "repl", "stream", "stream/consumers", "stream/promises",
    "stream/web", "string_decoder", "sys", "timers", "timers/promises", "tls", "trace_events",
    "tty", "undici", "url", "util", "util/types", "v8", "vm", "wasi", "worker_threads", "ws",
    "zlib",
];

/// Bun's `isBuiltin(name)`: a [`BUILTIN_MODULES`] name, with or without `node:`, or any
/// name of Node's alias table (`node:test`, `node:quic`).
pub(crate) fn is_builtin(name: &str) -> bool {
    let bare = name.strip_prefix("node:").unwrap_or(name);
    BUILTIN_MODULES.contains(&bare) || COMMON_ALIASES.iter().any(|entry| entry.key == name)
}

/// The library module that implements the builtin `name` ([`Resolved::Builtin`]), when x2
/// has it: `bun` is `internal:bun/bun`, the rest are their own specifiers.
pub(crate) fn library_specifier(name: &str) -> Option<&str> {
    let specifier = if name == "bun" { "internal:bun/bun" } else { name };
    library::contains(specifier).then_some(specifier)
}

/// Whether a builtin alias Bun keeps for a third-party package (`ws`, `undici`, …): where x2
/// has no module for it, the package itself is resolved instead.
fn is_package_override(name: &str) -> bool {
    !name.starts_with("node:") && !name.starts_with("bun") && !name.starts_with("internal") && !name.starts_with("x2:")
}

/// Resolves `specifier` for a request of `kind` from the absolute directory `dir` returns.
/// `dir` runs only for specifiers resolved against a directory (paths, relative, `#` and
/// bare ones): builtin, `internal:`, `py:` and URL specifiers skip it, so they never pay for
/// a working-directory lookup (`getcwd`, an open, `fcntl` and close on macOS).
///
/// # Errors
/// The [`Failure`] that makes the specifier unresolvable.
pub(crate) fn resolve(specifier: &str, dir: impl FnOnce() -> String, kind: Kind) -> Result<Resolved, Failure> {
    if let Some(name) = specifier.strip_prefix("py:") {
        return Ok(Resolved::Python(name.to_owned()));
    }
    if specifier.starts_with("internal:") && library::contains(specifier) {
        return Ok(Resolved::Internal(specifier.to_owned()));
    }
    if let Some(name) = builtin(specifier)
        && (library_specifier(name).is_some() || !is_package_override(name))
    {
        return Ok(Resolved::Builtin(name));
    }
    if specifier.starts_with("node:") {
        return Err(Failure::UnknownBuiltin);
    }
    if specifier.starts_with("data:") {
        return Err(Failure::InvalidUrl("Cannot resolve invalid data URL"));
    }
    // File URLs are independent of the importer and must not evaluate the cwd callback.
    let dir = if specifier.starts_with("file://") { String::new() } else { dir() };
    // Do not allocate key strings for a hit. The two request kinds can select different
    // exports or different extensions for the same importer and specifier.
    type Requests = [FastMap<Box<str>, Resolved>; 2];
    static PATHS: LazyLock<Mutex<FastMap<Box<str>, Requests>>> = LazyLock::new(Mutex::default);
    if let Some(resolved) = lock(&PATHS).get(dir.as_str()).and_then(|cache| cache[kind as usize].get(specifier)) {
        return Ok(resolved.clone());
    }
    let mut found = resolve_from(&mut Probes::default(), specifier, &dir, Request { kind, build: None });
    if matches!(found, Err(Failure::ModuleNotFound | Failure::PackageNotFound(_))) {
        found = resolve_from(&mut Probes::retry(), specifier, &dir, Request { kind, build: None });
    }
    if let Ok(resolved @ Resolved::File(_)) = &found {
        let mut paths = lock(&PATHS);
        let requests = match paths.get_mut(dir.as_str()) {
            Some(cached) => cached,
            None => paths.entry(dir.into_boxed_str()).or_default(),
        };
        requests[kind as usize].insert(specifier.into(), resolved.clone());
    }
    found
}

/// Build package selection does not use the runtime's sticky path cache. A build
/// can select a different condition set or observe changed package metadata.
pub(super) fn resolve_build(
    specifier: &str, dir: &str, kind: Kind, target: BuildTarget, conditions: &str,
) -> Result<Resolved, Failure> {
    if let Some(name) = builtin(specifier)
        && !name.starts_with("x2:")
        && (!is_package_override(name) || target == BuildTarget::Bun && library_specifier(name).is_some())
    {
        return Ok(Resolved::Builtin(name));
    }
    if specifier.starts_with("node:") {
        return Err(Failure::UnknownBuiltin);
    }
    resolve_from(&mut Probes::retry(), specifier, dir, Request { kind, build: Some((target, conditions)) })
}

/// [`resolve`] of a specifier resolved against the absolute directory `dir`.
fn resolve_from(pass: &mut Probes, specifier: &str, dir: &str, kind: Request<'_>) -> Result<Resolved, Failure> {
    if let Some(rest) = specifier.strip_prefix("file://") {
        let path = normalize(&file_url_path(rest).ok_or(Failure::InvalidUrl("Cannot resolve invalid file URL"))?);
        return load_as_file_or_directory(pass, &path, kind).map(Resolved::File).ok_or(Failure::ModuleNotFound);
    }
    if specifier.starts_with('/') {
        if let Some(found) = super::tsconfig::resolve_in(pass, dir, specifier, tsconfig_kind(kind.kind)) {
            return Ok(Resolved::File(found));
        }
        let path = normalize(specifier);
        return load_as_file_or_directory(pass, &path, kind)
            .or_else(|| kind.build.is_none().then(|| load_python(pass, &path)).flatten())
            .map(Resolved::File)
            .ok_or(Failure::ModuleNotFound);
    }
    if is_relative(specifier) {
        let mut joined = normalize(&format!("{dir}/{specifier}"));
        if specifier.ends_with('/') || specifier == "." || specifier == ".." {
            joined.push('/');
        }
        return load_as_file_or_directory(pass, &joined, kind)
            .or_else(|| kind.build.is_none().then(|| load_python(pass, &joined)).flatten())
            .map(Resolved::File)
            .ok_or(Failure::ModuleNotFound);
    }
    if specifier.starts_with('#') {
        return resolve_package_import(pass, specifier, dir, kind);
    }
    if let Some(found) = super::tsconfig::resolve_in(pass, dir, specifier, tsconfig_kind(kind.kind)) {
        return Ok(Resolved::File(found));
    }
    resolve_bare(pass, specifier, dir, kind).map(Resolved::File)
}

const fn tsconfig_kind(kind: Kind) -> super::tsconfig::Kind {
    match kind {
        Kind::Import => super::tsconfig::Kind::Import,
        Kind::Require => super::tsconfig::Kind::Require,
    }
}

/// `./x`, `../x`, `.` and `..`.
pub(crate) fn is_relative(specifier: &str) -> bool {
    specifier == "." || specifier == ".." || specifier.starts_with("./") || specifier.starts_with("../")
}

/// The package name of a bare specifier (`@scope/name` or `name`) and its subpath (`.` or
/// `./rest`); `None` for an invalid name (empty, or a scope without a name).
pub(crate) fn split_package(specifier: &str) -> Option<(&str, String)> {
    let end = if specifier.starts_with('@') {
        let scope = specifier.find('/')?;
        if scope == 1 || scope + 1 == specifier.len() {
            return None;
        }
        specifier[scope + 1..].find('/').map_or(specifier.len(), |slash| scope + 1 + slash)
    } else {
        specifier.find('/').unwrap_or(specifier.len())
    };
    let name = &specifier[..end];
    if name.is_empty() {
        return None;
    }
    let subpath = if end == specifier.len() { ".".to_owned() } else { format!(".{}", &specifier[end..]) };
    Some((name, subpath))
}

/// A bare specifier: self-reference, then the `node_modules` folders from `dir` up.
fn resolve_bare(pass: &mut Probes, specifier: &str, dir: &str, kind: Request<'_>) -> Result<String, Failure> {
    let Some((name, subpath)) = split_package(specifier) else {
        return Err(Failure::PackageNotFound(specifier.to_owned()));
    };
    let missing = || Failure::PackageNotFound(name.to_owned());
    if let Some((package_dir, package)) = nearest_package(pass, dir)
        && package.name.as_deref() == Some(name)
        && let Some(exports) = &package.exports
    {
        return resolve_exports(pass, &package_dir, &subpath, exports, kind).ok_or_else(missing);
    }
    // Skip the entire family of extension, directory and manifest probes when there is
    // no node_modules at this ancestor. A package itself can still be a file, not a dir.
    for here in std::iter::successors((!cache::force()).then_some(dir), |here| parent_dir(here)) {
        if basename(here) == "node_modules" {
            continue;
        }
        let modules = join(here, "node_modules");
        if pass.is_dir(&modules)
            && let Some(found) = resolve_installed(pass, &join(&modules, name), &subpath, kind)
        {
            return found.ok_or_else(missing);
        }
    }
    if let Some(paths) = std::env::var_os("NODE_PATH") {
        for root in std::env::split_paths(&paths).filter(|p| !p.as_os_str().is_empty()) {
            if let Some(found) = load_as_file_or_directory(pass, root.join(specifier).to_str().ok_or_else(missing)?, kind) {
                return Ok(found);
            }
        }
    }
    cache::package_dir(pass, name, dir)
        .and_then(|path| resolve_installed(pass, path.to_str()?, &subpath, kind)?)
        .ok_or_else(missing)
}

/// `Some(None)` means `exports` explicitly prevents any fallback to an outer package.
fn resolve_installed(pass: &mut Probes, package_dir: &str, subpath: &str, kind: Request<'_>) -> Option<Option<String>> {
    if let Some(package) = package_json(pass, package_dir)
        && let Some(exports) = &package.exports
    {
        return Some(resolve_exports(pass, package_dir, subpath, exports, kind));
    }
    let found = match subpath.strip_prefix("./") {
        Some(path) => load_as_file_or_directory(pass, &format!("{package_dir}/{path}"), kind),
        None => load_as_file_or_directory(pass, package_dir, kind),
    };
    found.map(Some)
}

/// `#name` through the `imports` of the nearest `package.json` above `dir`.
fn resolve_package_import(pass: &mut Probes, specifier: &str, dir: &str, kind: Request<'_>) -> Result<Resolved, Failure> {
    let missing = || Failure::PackageNotFound(specifier.to_owned());
    if specifier == "#" || specifier.starts_with("#/") {
        return Err(missing());
    }
    let (package_dir, package) = nearest_package(pass, dir).ok_or_else(missing)?;
    let imports = package.imports.as_ref().ok_or_else(missing)?;
    if !matches!(imports, Json::Object(_)) {
        return Err(missing());
    }
    match resolve_map(&package_dir, specifier, imports, true, kind) {
        Target::Path(path, exactness) => finish_target(pass, &path, exactness, kind).map(Resolved::File).ok_or_else(missing),
        Target::Package(bare) => {
            if let Some(name) = builtin(&bare) {
                return Ok(Resolved::Builtin(name));
            }
            resolve_bare(pass, &bare, &package_dir, kind).map(Resolved::File)
        }
        Target::Undefined | Target::Null | Target::Invalid => Err(missing()),
    }
}

/// The file `exports` of the package at `package_dir` maps `subpath` (`.` or `./x`) to.
fn resolve_exports(pass: &mut Probes, package_dir: &str, subpath: &str, exports: &Json, kind: Request<'_>) -> Option<String> {
    let keyed = matches!(exports, Json::Object(entries) if entries.iter().any(|(key, _)| key.starts_with('.')));
    let target = if subpath == "." {
        let main = if keyed { exports.get(".")? } else { exports };
        if matches!(main, Json::Null) {
            return None;
        }
        resolve_target(package_dir, main, "", false, false, kind)
    } else if keyed {
        resolve_map(package_dir, subpath, exports, false, kind)
    } else {
        return None;
    };
    match target {
        Target::Path(path, exactness) => finish_target(pass, &path, exactness, kind),
        Target::Package(_) | Target::Undefined | Target::Null | Target::Invalid => None,
    }
}

/// How a target path was matched: Bun probes extensions only for wildcard and directory
/// matches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exactness {
    /// A key without `*` or trailing `/`.
    Exact,
    /// A `*` pattern.
    Pattern,
    /// A key ending in `/` (deprecated folder mapping).
    Inexact,
}

/// The outcome of `PACKAGE_TARGET_RESOLVE`.
enum Target {
    /// A path in the package.
    Path(String, Exactness),
    /// A bare specifier an `imports` target names, resolved as a package.
    Package(String),
    /// No condition matched.
    Undefined,
    /// `null`: explicitly not exported.
    Null,
    /// An invalid target.
    Invalid,
}

/// `PACKAGE_IMPORTS_EXPORTS_RESOLVE`: `key` against the keys of the object `map`.
fn resolve_map(package_dir: &str, key: &str, map: &Json, imports: bool, kind: Request<'_>) -> Target {
    let Json::Object(entries) = map else { return Target::Invalid };
    if !key.ends_with('/') && !key.contains('*')
        && let Some(target) = map.get(key)
    {
        return resolve_target(package_dir, target, "", false, imports, kind);
    }
    // Expansion keys (with `*`, or ending in `/`), most specific first (`PATTERN_KEY_COMPARE`).
    let mut expansions: Vec<&(String, Json)> =
        entries.iter().filter(|(entry, _)| entry.contains('*') || entry.ends_with('/')).collect();
    expansions.sort_by(|(a, _), (b, _)| {
        let base = |text: &str| text.find('*').map_or(text.len(), |star| star + 1);
        base(b).cmp(&base(a)).then_with(|| b.len().cmp(&a.len()))
    });
    for (expansion, target) in expansions {
        if let Some(star) = expansion.find('*') {
            let (base, trailer) = (&expansion[..star], &expansion[star + 1..]);
            if key.starts_with(base)
                && (trailer.is_empty() || (key.ends_with(trailer) && key.len() >= expansion.len()))
            {
                let matched = &key[base.len()..key.len() - trailer.len()];
                return resolve_target(package_dir, target, matched, true, imports, kind);
            }
        } else if let Some(rest) = key.strip_prefix(expansion.as_str()) {
            return match resolve_target(package_dir, target, rest, false, imports, kind) {
                Target::Path(path, _) => Target::Path(path, Exactness::Inexact),
                other => other,
            };
        }
    }
    Target::Null
}

/// `PACKAGE_TARGET_RESOLVE` of `target` with the matched `subpath`.
fn resolve_target(package_dir: &str, target: &Json, subpath: &str, pattern: bool, imports: bool, kind: Request<'_>) -> Target {
    match target {
        Json::String(text) => {
            if !pattern && !subpath.is_empty() && !text.ends_with('/') {
                return Target::Invalid;
            }
            if !subpath.is_empty() && invalid_subpath_segment(subpath) {
                return Target::Invalid;
            }
            if !text.starts_with("./") {
                if imports && !text.starts_with("../") && !text.starts_with('/') {
                    return Target::Package(if pattern { text.replace('*', subpath) } else { format!("{text}{subpath}") });
                }
                return Target::Invalid;
            }
            if invalid_target_segment(text) {
                return Target::Invalid;
            }
            let resolved = normalize(&format!("{package_dir}/{text}"));
            if pattern {
                Target::Path(resolved.replace('*', subpath), Exactness::Pattern)
            } else {
                let mut joined = normalize(&format!("{package_dir}/{text}{subpath}"));
                if subpath.ends_with('/') || (subpath.is_empty() && text.ends_with('/')) {
                    joined.push('/');
                }
                Target::Path(joined, Exactness::Exact)
            }
        }
        Json::Object(entries) => {
            for (condition, value) in entries {
                if kind.condition(condition) {
                    match resolve_target(package_dir, value, subpath, pattern, imports, kind) {
                        Target::Undefined => {}
                        other => return other,
                    }
                }
            }
            Target::Undefined
        }
        Json::Array(items) => {
            if items.is_empty() {
                return Target::Null;
            }
            let mut last = Target::Undefined;
            for item in items {
                match resolve_target(package_dir, item, subpath, pattern, imports, kind) {
                    Target::Invalid => last = Target::Invalid,
                    Target::Null => last = Target::Null,
                    Target::Undefined => {}
                    other => return other,
                }
            }
            last
        }
        Json::Null => Target::Null,
        _ => Target::Invalid,
    }
}

/// The file an `exports`/`imports` target path names: the exact file; for a wildcard or
/// folder match also the extension probes and `.js` → `.ts` rewrites (and, for a folder
/// match, a directory).
fn finish_target(pass: &mut Probes, path: &str, exactness: Exactness, kind: Request<'_>) -> Option<String> {
    let path = percent_decode(path)?;
    if path.ends_with('/') {
        return (exactness == Exactness::Inexact).then(|| load_as_directory(pass, &path, kind)).flatten();
    }
    if let Some(found) = pass.file(&path) {
        return Some(found);
    }
    match exactness {
        Exactness::Exact => load_rewritten(pass, &path),
        Exactness::Pattern => load_as_file(pass, &path, kind.extensions()),
        Exactness::Inexact => load_as_file_or_directory(pass, &path, kind),
    }
}

/// `"."`, `".."` or `"node_modules"`, any case, percent-encoded or not.
fn invalid_segment(segment: &str) -> bool {
    let decoded = percent_decode(segment).unwrap_or_else(|| segment.to_owned()).to_ascii_lowercase();
    decoded == "." || decoded == ".." || decoded == "node_modules"
}

/// An invalid segment after the first one of an `exports` target.
fn invalid_target_segment(target: &str) -> bool {
    target.split(['/', '\\']).skip(1).any(|segment| !segment.is_empty() && invalid_segment(segment))
}

/// An invalid segment anywhere in the part of a specifier a pattern matched.
fn invalid_subpath_segment(subpath: &str) -> bool {
    subpath.split(['/', '\\']).any(|segment| !segment.is_empty() && invalid_segment(segment))
}

/// `text` with `%XX` escapes decoded; `None` for an encoded `/` or `\` or invalid UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    if !text.contains('%') {
        return Some(text.to_owned());
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The path of a `file://` URL's remainder (`/abs/path`, or `localhost/abs/path`).
fn file_url_path(rest: &str) -> Option<String> {
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    percent_decode(&rest[..end])
}

// ---------------------------------------------------------------------------------------------
// Files and directories
// ---------------------------------------------------------------------------------------------

/// A path probed as a file, then (or only, with a trailing `/`) as a directory.
fn load_as_file_or_directory(pass: &mut Probes, path: &str, kind: Request<'_>) -> Option<String> {
    if !path.ends_with('/')
        && let Some(found) = load_as_file(pass, path, kind.extensions())
    {
        return Some(found);
    }
    let dir = path.trim_end_matches('/');
    let dir = if dir.is_empty() { "/" } else { dir };
    pass.is_dir(dir).then(|| load_as_directory(pass, dir, kind)).flatten()
}

/// `path` as is, with each of `extensions`, then TypeScript's rewrites of its extension.
fn load_as_file(pass: &mut Probes, path: &str, extensions: &[&str]) -> Option<String> {
    pass.file(path).or_else(|| pass.extensions(path, "", extensions)).or_else(|| load_rewritten(pass, path))
}

/// TypeScript's `./foo.js` → `./foo.ts` (esbuild's `rewrittenFileExtensions`, plus Bun's
/// `.js` → `.mts`); `.mjs`/`.cjs` are not rewritten inside `node_modules`.
fn load_rewritten(pass: &mut Probes, path: &str) -> Option<String> {
    let base = basename(path);
    let dot = base.rfind('.')?;
    let extension = &base[dot..];
    let inside_node_modules = path.split('/').any(|segment| segment == "node_modules");
    let rewrites: &[&str] = match extension {
        ".js" | ".jsx" => &[".ts", ".tsx", ".mts"],
        ".mjs" if !inside_node_modules => &[".mts"],
        ".cjs" if !inside_node_modules => &[".cts"],
        _ => &[],
    };
    let stem = &path[..path.len() - extension.len()];
    pass.extensions(stem, "", rewrites)
}

/// x2's Python modules by path: `<path>.py`, then the package `<path>/__init__.py`.
fn load_python(pass: &mut Probes, path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    pass.file(&format!("{path}.py")).or_else(|| pass.file(&format!("{path}/__init__.py")))
}

/// A directory: its `package.json` main fields, then its `index` file.
fn load_as_directory(pass: &mut Probes, dir: &str, kind: Request<'_>) -> Option<String> {
    let dir = dir.trim_end_matches('/');
    let dir = if dir.is_empty() { "/" } else { dir };
    if let Some(package) = package_json(pass, dir) {
        for &key in kind.main_fields() {
            let Some(field) = package.main_fields.iter().find(|(name, _)| name == key).map(|(_, value)| value) else {
                continue;
            };
            let extensions = if key == "main" { MAIN_FIELD_EXTENSIONS } else { kind.extensions() };
            let Some(found) = load_main_field(pass, dir, field, extensions) else { continue };
            if kind.build.is_some() || key == "main" {
                return Some(found);
            }
            // Bun's `auto_main` for the runtime: `main` (or an implicit `index`) wins over
            // `module` and `jsnext:main` whenever it resolves.
            let main = match package.main_fields.iter().find(|(name, _)| name == "main") {
                Some((_, main)) if !main.is_empty() => load_main_field(pass, dir, main, MAIN_FIELD_EXTENSIONS),
                Some(_) => None,
                None => load_index(pass, dir, MAIN_FIELD_EXTENSIONS),
            };
            return Some(main.unwrap_or(found));
        }
    }
    load_index(pass, dir, kind.extensions())
}

/// `index` with each extension in `dir`.
fn load_index(pass: &mut Probes, dir: &str, extensions: &[&str]) -> Option<String> {
    pass.extensions(dir.trim_end_matches('/'), "/index", extensions)
}

/// The file a main field's value names, relative to the package directory.
fn load_main_field(pass: &mut Probes, dir: &str, field: &str, extensions: &[&str]) -> Option<String> {
    let path = normalize(&format!("{dir}/{field}"));
    load_as_file(pass, &path, extensions).or_else(|| pass.is_dir(&path).then(|| load_index(pass, &path, extensions)).flatten())
}

// ---------------------------------------------------------------------------------------------
// package.json
// ---------------------------------------------------------------------------------------------

/// What resolution reads from a `package.json`.
pub(crate) struct Package {
    /// `name`.
    pub(crate) name: Option<String>,
    /// `exports`, when present and not `undefined`-like.
    exports: Option<Json>,
    /// `imports`.
    imports: Option<Json>,
    /// Dependency declarations used by Bun's package-cache resolver.
    dependencies: HashMap<String, String>,
    /// The string main fields present, by key.
    main_fields: Vec<(String, String)>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Includes negative lookups: retrying a miss replaces the containing snapshot.
fn package_json(pass: &mut Probes, dir: &str) -> Option<Arc<Package>> {
    let directory = pass.directory(dir);
    directory.package.get_or_init(|| parse_package(directory.manifest(dir)?)).clone()
}

fn parse_package(bytes: &[u8]) -> Option<Arc<Package>> {
    Json::parse(std::str::from_utf8(bytes).ok()?)
        .map(|json| {
            let text = |key: &str| match json.get(key) {
                Some(Json::String(value)) => Some(value.clone()),
                _ => None,
            };
            Arc::new(Package {
                name: text("name"),
                exports: json.get("exports").cloned(),
                imports: json.get("imports").cloned(),
                dependencies: ["peerDependencies", "devDependencies", "dependencies", "optionalDependencies"]
                    .into_iter()
                    .filter_map(|field| match json.get(field) {
                        Some(Json::Object(entries)) => Some(entries),
                        _ => None,
                    })
                    .flatten()
                    .filter_map(|(name, range)| match range {
                        Json::String(version) => Some((name.clone(), version.clone())),
                        _ => None,
                    })
                    .collect(),
                main_fields: MAIN_FIELDS.into_iter().chain(["browser"])
                    .filter_map(|key| text(key).map(|value| (key.to_owned(), value)))
                    .collect(),
            })
        })
}

/// The nearest directory at or above `dir` with a `package.json`, and that file.
fn nearest_package(pass: &mut Probes, dir: &str) -> Option<(String, Arc<Package>)> {
    let mut current = Some(dir);
    while let Some(here) = current {
        if let Some(package) = package_json(pass, here) {
            return Some((here.to_owned(), package));
        }
        current = parent_dir(here);
    }
    None
}

/// A JSON value with object keys in source order (conditions are ordered).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// The value of `key` in an object (the last of repeated keys, as `JSON.parse` keeps).
    pub(crate) fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(entries) => entries.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value),
            _ => None,
        }
    }

    /// Parses `text` as JSON, accepting a byte-order mark, comments and trailing commas
    /// as Bun's `package.json` parser does.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parser = JsonParser { bytes: text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes(), at: 0 };
        let value = parser.value(0)?;
        parser.space();
        (parser.at == parser.bytes.len()).then_some(value)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl JsonParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    /// Skips whitespace and `//` / `/* */` comments.
    fn space(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.at += 1,
                Some(b'/') if self.bytes.get(self.at + 1) == Some(&b'/') => {
                    while self.peek().is_some_and(|byte| byte != b'\n') {
                        self.at += 1;
                    }
                }
                Some(b'/') if self.bytes.get(self.at + 1) == Some(&b'*') => {
                    self.at += 2;
                    while self.at < self.bytes.len() && !self.bytes[self.at..].starts_with(b"*/") {
                        self.at += 1;
                    }
                    self.at = (self.at + 2).min(self.bytes.len());
                }
                _ => return,
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > 256 {
            return None;
        }
        self.space();
        match self.peek()? {
            b'{' => {
                self.at += 1;
                let mut entries = Vec::new();
                loop {
                    self.space();
                    if self.peek()? == b'}' {
                        self.at += 1;
                        return Some(Json::Object(entries));
                    }
                    let key = self.string()?;
                    self.space();
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.at += 1;
                    let value = self.value(depth + 1)?;
                    entries.push((key, value));
                    self.space();
                    match self.peek()? {
                        b',' => self.at += 1,
                        b'}' => {}
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                loop {
                    self.space();
                    if self.peek()? == b']' {
                        self.at += 1;
                        return Some(Json::Array(items));
                    }
                    items.push(self.value(depth + 1)?);
                    self.space();
                    match self.peek()? {
                        b',' => self.at += 1,
                        b']' => {}
                        _ => return None,
                    }
                }
            }
            b'"' => self.string().map(Json::String),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'n' => self.word("null", Json::Null),
            _ => {
                let start = self.at;
                while self.peek().is_some_and(|byte| matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) {
                    self.at += 1;
                }
                core::str::from_utf8(&self.bytes[start..self.at]).ok()?.parse().ok().map(Json::Number)
            }
        }
    }

    fn word(&mut self, word: &str, value: Json) -> Option<Json> {
        self.bytes[self.at..].starts_with(word.as_bytes()).then(|| {
            self.at += word.len();
            value
        })
    }

    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while self.peek().is_some_and(|byte| byte != b'"' && byte != b'\\') {
                self.at += 1;
            }
            out.push_str(core::str::from_utf8(&self.bytes[start..self.at]).ok()?);
            match self.peek()? {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                _ => {
                    self.at += 1;
                    let escape = self.peek()?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut unit = self.hex4()?;
                            if (0xd800..0xdc00).contains(&unit) && self.bytes[self.at..].starts_with(b"\\u") {
                                self.at += 2;
                                let low = self.hex4()?;
                                unit = 0x10000 + ((unit - 0xd800) << 10) + (low.wrapping_sub(0xdc00) & 0x3ff);
                            }
                            out.push(char::from_u32(unit).unwrap_or('\u{fffd}'));
                        }
                        _ => return None,
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.bytes.get(self.at..self.at + 4)?;
        self.at += 4;
        digits.iter().try_fold(0u32, |acc, &byte| Some(acc << 4 | u32::from(hex(byte)?)))
    }
}

// ---------------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------------

fn join(base: &str, path: &str) -> String {
    if base.ends_with('/') { format!("{base}{path}") } else { format!("{base}/{path}") }
}

/// An absolute path with `.`/`..` segments and repeated slashes removed (a trailing slash
/// is dropped).
pub(crate) fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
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

/// The parent of an absolute directory; `None` at the root.
pub(crate) fn parent_dir(dir: &str) -> Option<&str> {
    if dir == "/" || dir.is_empty() {
        return None;
    }
    let trimmed = dir.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => Some("/"),
        Some(slash) => Some(&trimmed[..slash]),
        None => None,
    }
}

/// The directory part of an absolute file path.
pub(crate) fn dirname(path: &str) -> &str {
    parent_dir(path).unwrap_or("/")
}

fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// The absolute form of `path` against the working directory.
pub(crate) fn absolute(path: &str) -> String {
    if path.starts_with('/') {
        return normalize(path);
    }
    let cwd = std::env::current_dir().map_or_else(|_| "/".to_owned(), |dir| dir.to_string_lossy().into_owned());
    normalize(&format!("{cwd}/{path}"))
}
