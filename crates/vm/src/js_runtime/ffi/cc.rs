//! `cc()`: compiles C sources with TinyCC and binds their functions (Bun's `Bun__FFI__cc`).
//!
//! Options are read and checked in Bun's order and with its messages. The compiler gets, in
//! this order: the staged compiler-runtime headers ([`staged_headers`]), Homebrew's and
//! `/usr/local`'s directories where they exist, `C_INCLUDE_PATH`/`LIBRARY_PATH`, the
//! `include` directories, the `define`s and the sources; then the `library` directories and
//! libraries. Undefined symbols of the compiled code resolve to Node-API (`napi_*`) when
//! the runtime has it, then to the process (`dlsym`). Each declared symbol is bound like a
//! `dlopen` symbol, except that `napi_env`/`napi_value` are allowed: the wrapper passes the
//! realm's env, converts values through Node-API handles inside a handle scope, and throws
//! an exception the C code left pending.
//!
//! The staged headers (`include/*.h`) are TinyCC's, as Bun ships them in `src/runtime/ffi`.

use std::ffi::c_void;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

use abi::{Thread, Value};
use objects::list::List;
use objects::string::Str;
use objects::{Gc, PyResult, Rt};

use super::super::ops_helpers::js_truthy;
use super::super::{is_callable, is_js_object, name, napi_hooks, own_keys, rust_text, vm_of};
use super::library::{self, Style, reject_buffer_length};
use super::signature::{self, array_items, get_own, get_present};
use super::types::Signature;
use super::{ErrorKind, argument, invalid_arguments, throw};
use crate::VmThread;
use crate::registry::StateKey;

/// TinyCC's options unless `flags` or `BUN_TCC_OPTIONS` replace them.
const DEFAULT_OPTIONS: &str = "-std=c11 -Wl,--export-all-symbols -g -O2";

/// The compiler-runtime headers `cc()` stages (Bun's `CompilerRtSources::SOURCES`).
const RUNTIME_HEADERS: [(&str, &[u8]); 7] = [
    ("stdbool.h", include_bytes!("include/stdbool.h")),
    ("stdarg.h", include_bytes!("include/stdarg.h")),
    ("stdnoreturn.h", include_bytes!("include/stdnoreturn.h")),
    ("stdalign.h", include_bytes!("include/stdalign.h")),
    ("tgmath.h", include_bytes!("include/tgmath.h")),
    ("stddef.h", include_bytes!("include/stddef.h")),
    ("varargs.h", b"// empty"),
];

/// Set on a realm (`--no-ffi-cc`, `--no-addons`): `cc()` throws `ERR_FFI_CC_DISABLED`.
static CC_DISABLED: StateKey = StateKey::new("js.ffi.cc_disabled");

/// Disables `cc()` in `vm`'s realm. A Worker's realm inherits its parent's setting: whoever
/// creates Worker realms calls this on the new realm when [`ffi_cc_disabled`] holds for the
/// parent.
pub fn set_ffi_cc_disabled(vm: &mut VmThread) {
    vm.set_state(&CC_DISABLED, Value::TRUE);
}

/// Whether `cc()` is disabled in `vm`'s realm.
pub fn ffi_cc_disabled(vm: &VmThread) -> bool {
    vm.state(&CC_DISABLED) == Value::TRUE
}

// ---------------------------------------------------------------------------------------
// Node-API entry points of generated code.
// ---------------------------------------------------------------------------------------

unsafe extern "C" fn x2_ffi_napi_env(th: *mut Thread) -> *mut c_void {
    // SAFETY: generated code passes the running thread.
    let vm = unsafe { VmThread::from_thread(th) };
    napi_hooks().map_or(core::ptr::null_mut(), |hooks| (hooks.ffi_env)(vm))
}

unsafe extern "C" fn x2_ffi_napi_open(env: *mut c_void) -> *mut c_void {
    napi_hooks().map_or(core::ptr::null_mut(), |hooks| (hooks.open_scope)(env))
}

unsafe extern "C" fn x2_ffi_napi_close(env: *mut c_void, scope: *mut c_void) {
    if let Some(hooks) = napi_hooks() {
        (hooks.close_scope)(env, scope);
    }
}

unsafe extern "C" fn x2_ffi_napi_throw(th: *mut Thread, env: *mut c_void) -> bool {
    // SAFETY: generated code passes the running thread.
    let vm = unsafe { VmThread::from_thread(th) };
    napi_hooks().is_some_and(|hooks| (hooks.throw_pending)(vm, env))
}

unsafe extern "C" fn x2_ffi_to_napi(env: *mut c_void, value: u64) -> u64 {
    napi_hooks().map_or(0, |hooks| (hooks.to_napi)(env, Value::from_bits(value)) as u64)
}

unsafe extern "C" fn x2_ffi_from_napi(env: *mut c_void, handle: *mut c_void) -> u64 {
    napi_hooks().map_or(Value::UNDEFINED, |hooks| (hooks.from_napi)(env, handle)).to_bits()
}

/// The Node-API entry points generated wrappers call, for TinyCC's `add_symbol`.
pub(super) fn napi_entries() -> [(&'static str, *const c_void); 6] {
    [
        ("x2_ffi_napi_env", x2_ffi_napi_env as *const c_void),
        ("x2_ffi_napi_open", x2_ffi_napi_open as *const c_void),
        ("x2_ffi_napi_close", x2_ffi_napi_close as *const c_void),
        ("x2_ffi_napi_throw", x2_ffi_napi_throw as *const c_void),
        ("x2_ffi_to_napi", x2_ffi_to_napi as *const c_void),
        ("x2_ffi_from_napi", x2_ffi_from_napi as *const c_void),
    ]
}

// ---------------------------------------------------------------------------------------
// Staged headers.
// ---------------------------------------------------------------------------------------

/// The temporary directory Bun stages into: `BUN_TMPDIR`, else `TMPDIR`, else `/tmp`.
fn temporary_directory() -> PathBuf {
    for variable in ["BUN_TMPDIR", "TMPDIR"] {
        if let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
            return PathBuf::from(value);
        }
    }
    PathBuf::from("/tmp")
}

/// The staged runtime headers and their `node/` subdirectory: `bun-cc-<uid>` in the
/// temporary directory when it is (or can be made) a private directory of this user whose
/// entries can be written without following links, else a fresh `bun-cc-<random>`.
/// Staged once per process; `None` when nothing could be staged.
fn staged_headers() -> Option<&'static (PathBuf, PathBuf)> {
    static STAGED: LazyLock<Option<(PathBuf, PathBuf)>> = LazyLock::new(stage);
    STAGED.as_ref()
}

fn stage() -> Option<(PathBuf, PathBuf)> {
    let temporary = temporary_directory();
    if let Some(owned) = owned_directory(&temporary)
        && let Ok(staged) = populate(&owned)
    {
        return Some(staged);
    }
    for _ in 0..8 {
        let random = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), std::process::id());
        let fresh = temporary.join(format!("bun-cc-{random:016x}"));
        match fs::DirBuilder::new().mode(0o700).create(&fresh) {
            Ok(()) => return populate(&fresh).ok(),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

/// `bun-cc-<uid>`, made if missing; `None` unless it is a real directory owned by this
/// user and writable by no one else.
fn owned_directory(temporary: &Path) -> Option<PathBuf> {
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    let directory = temporary.join(format!("bun-cc-{uid}"));
    if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&directory)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return None;
    }
    let metadata = fs::symlink_metadata(&directory).ok()?;
    (metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o022 == 0).then_some(directory)
}

/// Publishes `contents` at `path` unless it already holds them: written to a fresh private
/// file beside it, then renamed over it, so another process compiling meanwhile reads the
/// old or the new file whole. No link at either path is followed.
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let regular = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    if regular && fs::read(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let temporary = path.with_file_name(format!(".{file_name}.{}", std::process::id()));
    // A leftover of a process with the same id is ours to replace.
    let _ = fs::remove_file(&temporary);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .and_then(|mut file| file.write_all(contents))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn populate(directory: &Path) -> io::Result<(PathBuf, PathBuf)> {
    for (header, contents) in RUNTIME_HEADERS {
        write_private(&directory.join(header), contents)?;
    }
    let node = directory.join("node");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&node)?;
    if let Some(hooks) = napi_hooks() {
        for &(header, contents) in (hooks.headers)() {
            write_private(&node.join(header), contents)?;
        }
    }
    Ok((fs::canonicalize(directory)?, fs::canonicalize(&node)?))
}

// ---------------------------------------------------------------------------------------
// Options.
// ---------------------------------------------------------------------------------------

/// Node's `determineSpecificType`, for `ERR_INVALID_ARG_TYPE` messages.
fn received(rt: &mut Rt, value: Value) -> String {
    if value.is_none() {
        return "null".to_owned();
    }
    if value.is_undefined() {
        return "undefined".to_owned();
    }
    if is_callable(rt, value) {
        let key = name(rt, "name").ok();
        let shown = key
            .and_then(|key| super::super::ops_helpers::get_prop(rt, value, key).ok())
            .and_then(Gc::<Str>::exact)
            .map(rust_text)
            .unwrap_or_default();
        return if shown.is_empty() { "function ".to_owned() } else { format!("function {shown}") };
    }
    if value.is_bool() {
        return format!("type boolean ({})", value.as_bool());
    }
    if value.is_int() || value.is_float() {
        let number = if value.is_int() { value.as_int() as f64 } else { value.as_f64() };
        return format!("type number ({})", super::super::ops_helpers::number_to_text(number));
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        let mut inspected = format!("'{}'", rust_text(text));
        if inspected.chars().count() > 28 {
            inspected = format!("{}...", inspected.chars().take(25).collect::<String>());
        }
        return format!("type string ({inspected})");
    }
    if value.is_list() {
        return "an instance of Array".to_owned();
    }
    "an instance of Object".to_owned()
}

/// Bun's `throwInvalidArgumentTypeValue`.
fn invalid_type(rt: &mut Rt, property: &str, expected: &str, value: Value) -> objects::Raised {
    let shown = received(rt, value);
    invalid_arguments(rt, &format!("The \"{property}\" argument must be of type {expected}. Received {shown}"))
}

/// Bun's `StringArray::from_js`: a string or an array of strings, empty ones dropped.
fn string_array(rt: &mut Rt, value: Value, property: &str) -> PyResult<Vec<String>> {
    if let Some(items) = Gc::<List>::exact(value) {
        let mut strings = Vec::new();
        for item in array_items(items) {
            let Some(text) = Gc::<Str>::exact(item) else {
                return Err(invalid_type(rt, property, "array of strings", item));
            };
            let text = rust_text(text);
            if !text.is_empty() {
                strings.push(text);
            }
        }
        return Ok(strings);
    }
    if value.is_undefined() {
        return Ok(Vec::new());
    }
    let Some(text) = Gc::<Str>::exact(value) else {
        return Err(invalid_type(rt, property, "array of strings", value));
    };
    let text = rust_text(text);
    Ok(if text.is_empty() { Vec::new() } else { vec![text] })
}

/// What `cc()` compiles.
struct Job {
    symbols: Vec<(String, Signature)>,
    libraries: Vec<String>,
    flags: Option<String>,
    defines: Vec<(String, String)>,
    includes: Vec<String>,
    sources: Vec<String>,
}

fn read_options(rt: &mut Rt, options: Value) -> PyResult<Job> {
    let table = get_own(rt, options, "symbols")?.unwrap_or(Value::UNDEFINED);
    if !is_js_object(table) {
        return Err(invalid_type(rt, "symbols", "object", table));
    }
    let declared = signature::symbols(rt, table)?;
    for symbol in &declared {
        reject_buffer_length(rt, &symbol.declaration.signature)?;
    }
    if declared.is_empty() {
        return Err(throw(rt, ErrorKind::Error, None, "Expected at least one exported symbol"));
    }
    let symbols: Vec<(String, Signature)> =
        declared.into_iter().map(|symbol| (symbol.name, symbol.declaration.signature)).collect();
    let libraries = match get_own(rt, options, "library")? {
        Some(value) => string_array(rt, value, "library")?,
        None => Vec::new(),
    };
    let mut flags = None;
    if let Some(value) = get_present(rt, options, "flags")?
        && js_truthy(value)
    {
        if let Some(items) = Gc::<List>::exact(value) {
            let mut joined = DEFAULT_OPTIONS.to_owned();
            for item in array_items(items) {
                let Some(text) = Gc::<Str>::exact(item) else {
                    return Err(invalid_type(rt, "flags", "array of strings", item));
                };
                let text = rust_text(text);
                if !text.is_empty() {
                    joined.push(' ');
                    joined.push_str(&text);
                }
            }
            flags = Some(joined);
        } else {
            let Some(text) = Gc::<Str>::exact(value) else {
                return Err(invalid_type(rt, "flags", "string", value));
            };
            let text = rust_text(text);
            if !text.is_empty() {
                flags = Some(text);
            }
        }
    }
    let mut defines = Vec::new();
    if let Some(value) = get_present(rt, options, "define")?
        && js_truthy(value)
        && is_js_object(value)
    {
        let keys = own_keys(rt, value)?;
        for key in array_items(keys) {
            let Some(text) = Gc::<Str>::exact(key) else {
                continue;
            };
            let macro_name = rust_text(text);
            if macro_name.is_empty() {
                continue;
            }
            let entry = super::super::ops_helpers::get_prop(rt, value, key)?;
            let body = Gc::<Str>::exact(entry).map(rust_text).unwrap_or_default();
            defines.push((macro_name, body));
        }
    }
    let includes = match get_present(rt, options, "include")? {
        Some(value) if js_truthy(value) => string_array(rt, value, "include")?,
        _ => Vec::new(),
    };
    let mut sources = vec![String::new()];
    if let Some(value) = get_own(rt, options, "source")? {
        if let Some(items) = Gc::<List>::exact(value) {
            let mut files = Vec::new();
            for item in array_items(items) {
                let Some(text) = Gc::<Str>::exact(item) else {
                    return Err(invalid_type(rt, "source", "array of strings", item));
                };
                files.push(rust_text(text));
            }
            if files.is_empty() {
                let shown = received(rt, value);
                return Err(throw(
                    rt,
                    ErrorKind::TypeError,
                    Some("ERR_INVALID_ARG_VALUE"),
                    &format!("The \"source\" argument must have at least one file. Received {shown}"),
                ));
            }
            sources = files;
        } else if let Some(text) = Gc::<Str>::exact(value) {
            sources = vec![rust_text(text)];
        } else {
            return Err(invalid_type(rt, "source", "string", value));
        }
    }
    Ok(Job { symbols, libraries, flags, defines, includes, sources })
}

// ---------------------------------------------------------------------------------------
// Compilation.
// ---------------------------------------------------------------------------------------

/// TinyCC's runtime library, which x86-64 code needs for some conversions and which the
/// embedded TinyCC does not link by itself (Bun compiles it into every `cc()` state too).
#[cfg(target_arch = "x86_64")]
const LIBTCC1: &str = include_str!("../../../../tcc/tinycc/lib/libtcc1.c");

/// A failed compilation: Bun's `<n> errors while compiling <file>` and the diagnostics.
fn compile_failure(rt: &mut Rt, file: &str, error: &tcc::Error) -> objects::Raised {
    let diagnostics = error.diagnostics();
    let mut message = format!("{} errors while compiling {file}\n", diagnostics.len());
    for diagnostic in diagnostics {
        message.push_str(diagnostic.trim_start_matches(|c: char| !c.is_ascii_graphic()));
        message.push('\n');
    }
    throw(rt, ErrorKind::Error, None, &message)
}

fn existing(path: &str) -> Option<&Path> {
    Path::new(path).is_dir().then(|| Path::new(path))
}

/// Compiles the job's sources; the image and each symbol's address.
fn compile(rt: &mut Rt, job: &Job) -> PyResult<(tcc::Image, Vec<usize>)> {
    let first = job.sources.first().cloned().unwrap_or_default();
    let fail = |rt: &mut Rt, file: &str, error: tcc::Error| compile_failure(rt, file, &error);
    let mut compiler = tcc::Compiler::new().map_err(|error| fail(rt, &first, error))?;
    let options = job
        .flags
        .clone()
        .or_else(|| std::env::var("BUN_TCC_OPTIONS").ok())
        .unwrap_or_else(|| DEFAULT_OPTIONS.to_owned());
    compiler.set_options(&options);
    if let Some((runtime, node)) = staged_headers() {
        compiler.add_sysinclude_path(runtime);
        compiler.add_sysinclude_path(node);
    }
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        if let Some(include) = existing("/opt/homebrew/include") {
            compiler.add_sysinclude_path(include);
        }
        if let Some(lib) = existing("/opt/homebrew/lib") {
            compiler.add_library_path(lib);
        }
    }
    if let Some(include) = existing("/usr/local/include") {
        compiler.add_sysinclude_path(include);
    }
    if let Some(lib) = existing("/usr/local/lib") {
        compiler.add_library_path(lib);
    }
    for (variable, include) in [("C_INCLUDE_PATH", true), ("LIBRARY_PATH", false)] {
        let Some(paths) = std::env::var_os(variable) else {
            continue;
        };
        for path in std::env::split_paths(&paths).filter(|path| !path.as_os_str().is_empty()) {
            if include {
                compiler.add_sysinclude_path(&path);
            } else {
                compiler.add_library_path(&path);
            }
        }
    }
    for include in &job.includes {
        compiler.add_sysinclude_path(Path::new(include));
    }
    library::add_libc_symbols(&mut compiler);
    #[cfg(target_arch = "x86_64")]
    {
        compiler.define("NEEDS_COMPILER_RT_FUNCTIONS", Some("1"));
        compiler.compile_string(LIBTCC1).map_err(|error| fail(rt, &first, error))?;
    }
    if let Some(hooks) = napi_hooks() {
        for &(symbol, address) in (hooks.exported_symbols)() {
            // SAFETY: Node-API's exported functions live for the process.
            unsafe { compiler.add_symbol(symbol, address) };
        }
    }
    for (macro_name, body) in &job.defines {
        compiler.define(macro_name, Some(body.as_str()));
    }
    for source in &job.sources {
        compiler.add_file(Path::new(source)).map_err(|error| fail(rt, source, error))?;
    }
    for library in &job.libraries {
        // Every library is registered; a missing one fails the compilation at the end.
        let _ = compiler.add_library(library);
    }
    let image = compiler.relocate().map_err(|error| fail(rt, &first, error))?;
    let mut addresses = Vec::with_capacity(job.symbols.len());
    for (symbol, _) in &job.symbols {
        let Some(address) = image.symbol(symbol) else {
            let quoted = serde_quote(symbol);
            return Err(throw(
                rt,
                ErrorKind::Error,
                None,
                &format!("{quoted} is missing from {first}. Was it included in the source code?"),
            ));
        };
        addresses.push(address as usize);
    }
    Ok((image, addresses))
}

/// A symbol name in double quotes, escaped as JSON (Bun's `fmt.quote`).
fn serde_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if (c as u32) < 0x20 => quoted.push_str(&format!("\\u{:04x}", c as u32)),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// `cc(options)` → `[handle, symbols]`.
pub(super) fn cc(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if ffi_cc_disabled(vm_of(rt)) {
        return Err(throw(
            rt,
            ErrorKind::Error,
            Some("ERR_FFI_CC_DISABLED"),
            "Cannot compile C code because the bun:ffi C compiler is disabled.",
        ));
    }
    let options = argument(args, 0);
    if !is_js_object(options) {
        return Err(invalid_arguments(rt, "Expected object"));
    }
    let job = read_options(rt, options)?;
    if napi_hooks().is_none() && job.symbols.iter().any(|(_, signature)| signature.needs_handle_scope()) {
        return Err(throw(rt, ErrorKind::Error, None, "bun:ffi: napi_env / napi_value need Node-API, which this runtime lacks"));
    }
    let (image, addresses) = compile(rt, &job)?;
    let resolved: Vec<(String, Signature, usize)> = job
        .symbols
        .into_iter()
        .zip(addresses)
        .map(|((symbol, signature), address)| (symbol, signature, address))
        .collect();
    let image = Rc::new(image);
    let (object, functions) = library::build_symbols(rt, &resolved, Style::Compiled(&image), None)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let handle = library::new_library(rt, core::ptr::null_mut(), functions)?;
        library::pair(rt, handle, object)
    })
}
