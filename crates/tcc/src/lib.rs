//! Embedded TinyCC: compiles C source in process into executable memory.
//!
//! `bun:ffi` uses it for `cc` and for the C wrappers it generates per symbol (ADR 0184). The
//! compiler is oven-sh's TinyCC fork at the commit Bun 1.4.4 pins, vendored unmodified under
//! `tinycc/` (LGPL-2.1-or-later, `tinycc/COPYING`) and built by `build.rs`.
//!
//! - **One lock.** TinyCC keeps compiler state in process globals and is built without its own
//!   locks, so every libtcc call made through this crate holds one process-wide lock.
//! - **Runtime headers.** TinyCC's own headers (`stddef.h`, `stdarg.h`, `float.h`, …, the files
//!   `make install` puts in `<tccdir>/include`) are embedded in the binary and written once per
//!   TinyCC commit to `<user cache>/x2/tcc-<commit>/include`, the user cache being
//!   `$XDG_CACHE_HOME`, `~/Library/Caches` (macOS) or `~/.cache` (`$TMPDIR/x2-<uid>` without a
//!   home). That directory is TinyCC's library path, so its default system include path
//!   `{B}/include` finds them. The directory must be a private directory of the current user;
//!   files whose contents differ are replaced atomically.
//! - **System headers and libraries.** On macOS, as Bun's `cc` does, the SDK named by `SDKROOT`
//!   or else by `xcrun -sdk macosx -show-sdk-path` contributes `usr/include` and `usr/lib`; on
//!   Linux, the multiarch `/usr/include/<arch>-linux-gnu` and `/usr/lib/<arch>-linux-gnu` (else
//!   `/usr/include` and `/usr/lib64`).
//! - **Executable memory.** The fork copies relocated code into writable pages and then makes
//!   the code pages read+execute (and flushes the instruction cache on arm64), so no page is
//!   ever writable and executable at once, as macOS on arm64 requires.
//! - **Undefined symbols** of the compiled code resolve, at [`Compiler::relocate`], to symbols
//!   added with [`Compiler::add_symbol`], then to symbols of the process (`dlsym`, skipped
//!   under `-nostdlib`) and of added libraries. Code TinyCC generates may call `memset` and
//!   `memmove` by itself (initializers, structure copies), so `-nostdlib` code needs them
//!   added.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::fs;
use std::io;
use std::mem::ManuallyDrop;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

/// The vendored TinyCC commit (set by `build.rs`).
const COMMIT: &str = env!("TCC_COMMIT");

/// `TCC_OUTPUT_MEMORY` from `libtcc.h`: relocate into memory of this process.
const TCC_OUTPUT_MEMORY: c_int = 1;

/// TinyCC's runtime headers, as `make install` copies them to `<tccdir>/include`.
const HEADERS: [(&str, &[u8]); 11] = [
    ("float.h", include_bytes!("../tinycc/include/float.h")),
    ("stdalign.h", include_bytes!("../tinycc/include/stdalign.h")),
    ("stdarg.h", include_bytes!("../tinycc/include/stdarg.h")),
    (
        "stdatomic.h",
        include_bytes!("../tinycc/include/stdatomic.h"),
    ),
    ("stdbool.h", include_bytes!("../tinycc/include/stdbool.h")),
    ("stddef.h", include_bytes!("../tinycc/include/stddef.h")),
    (
        "stdnoreturn.h",
        include_bytes!("../tinycc/include/stdnoreturn.h"),
    ),
    ("tccdefs.h", include_bytes!("../tinycc/include/tccdefs.h")),
    ("tgmath.h", include_bytes!("../tinycc/include/tgmath.h")),
    ("varargs.h", include_bytes!("../tinycc/include/varargs.h")),
    ("tcclib.h", include_bytes!("../tinycc/tcclib.h")),
];

/// libtcc's `TCCState`, only ever behind a pointer.
#[repr(C)]
struct TccState {
    _opaque: [u8; 0],
}

/// libtcc's `TCCErrorFunc`.
type ErrorFunc = unsafe extern "C" fn(opaque: *mut c_void, msg: *const c_char);

unsafe extern "C" {
    fn tcc_new() -> *mut TccState;
    fn tcc_delete(s: *mut TccState);
    fn tcc_set_lib_path(s: *mut TccState, path: *const c_char);
    fn tcc_set_error_func(s: *mut TccState, opaque: *mut c_void, func: Option<ErrorFunc>);
    fn tcc_set_options(s: *mut TccState, options: *const c_char) -> c_int;
    fn tcc_add_include_path(s: *mut TccState, path: *const c_char) -> c_int;
    fn tcc_add_sysinclude_path(s: *mut TccState, path: *const c_char) -> c_int;
    fn tcc_define_symbol(s: *mut TccState, sym: *const c_char, value: *const c_char);
    fn tcc_add_file(s: *mut TccState, path: *const c_char) -> c_int;
    fn tcc_compile_string(s: *mut TccState, source: *const c_char) -> c_int;
    fn tcc_set_output_type(s: *mut TccState, output_type: c_int) -> c_int;
    fn tcc_add_library_path(s: *mut TccState, path: *const c_char) -> c_int;
    fn tcc_add_library(s: *mut TccState, name: *const c_char) -> c_int;
    fn tcc_add_symbol(s: *mut TccState, name: *const c_char, value: *const c_void) -> c_int;
    fn tcc_relocate(s: *mut TccState) -> c_int;
    fn tcc_get_symbol(s: *mut TccState, name: *const c_char) -> *mut c_void;
}

/// Serializes every libtcc call: TinyCC's compiler state is process-global.
static LIBTCC: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    // The guarded data is `()`: a panic while holding the lock leaves nothing inconsistent.
    LIBTCC.lock().unwrap_or_else(PoisonError::into_inner)
}

/// TinyCC's error callback: appends `msg` to the compiler's diagnostics.
unsafe extern "C" fn collect(opaque: *mut c_void, msg: *const c_char) {
    // SAFETY: `opaque` is the diagnostics list `Compiler::new` registered. TinyCC calls this
    // only from inside a libtcc call made through `&mut Compiler`, which holds no reference to
    // the list across the call. `msg` is NUL-terminated and lives for the call.
    unsafe {
        let diagnostics = &mut *opaque.cast::<Vec<String>>();
        diagnostics.push(CStr::from_ptr(msg).to_string_lossy().into_owned());
    }
}

/// One TinyCC compilation: preprocessor setup, C sources and libraries, linked into an
/// [`Image`] by [`relocate`](Self::relocate).
///
/// The output type is set (and with it TinyCC's default and the platform's system paths) at
/// the first [`compile_string`](Self::compile_string), [`add_file`](Self::add_file),
/// [`add_library`](Self::add_library), [`add_symbol`](Self::add_symbol) or
/// [`relocate`](Self::relocate), so options such as `-nostdinc` passed to
/// [`set_options`](Self::set_options) before then take effect. Include and library paths
/// added before that point are searched ahead of the defaults, later ones after them.
///
/// A failure is sticky: once any call has failed (including a rejected option or a string
/// holding a NUL byte passed to an infallible method), every later fallible call returns an
/// [`Error`] with all diagnostics so far.
pub struct Compiler {
    state: NonNull<TccState>,
    /// Owned (`Box::into_raw`); TinyCC's error callback appends to it.
    diagnostics: NonNull<Vec<String>>,
    /// The output type and the system paths are set.
    prepared: bool,
    failed: bool,
}

// SAFETY: a TCCState has no thread affinity; every libtcc call on it holds the process-wide
// lock, and `&mut self` methods keep the compiler's own fields unshared.
unsafe impl Send for Compiler {}

impl Compiler {
    /// Creates a compilation state that relocates into memory, with TinyCC's runtime headers
    /// (staged on first use in the process, see the crate docs) as its library directory.
    ///
    /// # Errors
    /// The runtime headers cannot be staged, or TinyCC cannot allocate a state.
    pub fn new() -> Result<Self, Error> {
        let runtime = runtime_dir()?;
        // SAFETY: `tcc_new` has no preconditions; the lock serializes its use of globals.
        let state = unsafe {
            let _guard = lock();
            tcc_new()
        };
        let state = NonNull::new(state)
            .ok_or_else(|| Error::message("TinyCC could not allocate a compilation state"))?;
        let compiler = Self {
            state,
            diagnostics: NonNull::new(Box::into_raw(Box::default())).expect("Box is non-null"),
            prepared: false,
            failed: false,
        };
        // SAFETY: the state is live; the diagnostics list outlives it (freed after
        // `tcc_delete` in `Drop`, or after unregistering in `relocate`); `runtime` is
        // NUL-terminated and TinyCC copies it.
        unsafe {
            let _guard = lock();
            tcc_set_error_func(
                state.as_ptr(),
                compiler.diagnostics.as_ptr().cast(),
                Some(collect),
            );
            tcc_set_lib_path(state.as_ptr(), runtime.as_ptr());
        }
        Ok(compiler)
    }

    /// Defines the preprocessor macro `name` as `value`, like `-Dname=value`; `None` defines it
    /// as `1`, like `-Dname` (a `name` of the form `NAME=VALUE` then defines `NAME` as
    /// `VALUE`).
    pub fn define(&mut self, name: &str, value: Option<&str>) {
        let Some(name) = self.c_string(name.as_bytes(), "macro name") else {
            return;
        };
        let value = match value {
            Some(value) => match self.c_string(value.as_bytes(), "macro value") {
                Some(value) => Some(value),
                None => return,
            },
            None => None,
        };
        let value_ptr = value.as_ref().map_or(ptr::null(), |value| value.as_ptr());
        // SAFETY: the state is live; both strings are NUL-terminated (or `value_ptr` null) and
        // TinyCC copies them.
        unsafe {
            let _guard = lock();
            tcc_define_symbol(self.state.as_ptr(), name.as_ptr(), value_ptr);
        }
    }

    /// Adds a user include directory, searched for `#include "…"` and `#include <…>` before
    /// the system ones, like `-I`. TinyCC splits `path` at `:`.
    pub fn add_include_path(&mut self, path: &Path) {
        self.path_call(path, "include path", tcc_add_include_path);
    }

    /// Adds a system include directory, like `-isystem`. TinyCC splits `path` at `:`.
    pub fn add_sysinclude_path(&mut self, path: &Path) {
        self.path_call(path, "system include path", tcc_add_sysinclude_path);
    }

    /// Adds a directory searched by [`add_library`](Self::add_library), like `-L`. TinyCC
    /// splits `path` at `:`.
    pub fn add_library_path(&mut self, path: &Path) {
        self.path_call(path, "library path", tcc_add_library_path);
    }

    /// Links the library `name` (as `-lname`: `lib<name>.dylib`/`.tbd` on macOS, `.so` on
    /// Linux, then `.a`, in the library paths) whose symbols the code may then call.
    ///
    /// # Errors
    /// The library is not found or cannot be loaded.
    pub fn add_library(&mut self, name: &str) -> Result<(), Error> {
        let name = self.c_string_or_err(name.as_bytes(), "library name")?;
        self.prepare();
        self.check()?;
        let before = self.diagnostics().len();
        // SAFETY: the state is live and prepared; `name` is NUL-terminated.
        let ret = unsafe {
            let _guard = lock();
            tcc_add_library(self.state.as_ptr(), name.as_ptr())
        };
        self.finish(ret, before, || {
            format!("library '{}' not found", name.to_string_lossy())
        })
    }

    /// Defines the global symbol `name` at `addr`, so the compiled code can call or read it.
    ///
    /// # Safety
    /// Compiled code that names `name` uses `addr` as what its declaration says: a function it
    /// calls with that signature or an object it reads and writes. `addr` must be valid for
    /// that use for as long as such code can run.
    pub unsafe fn add_symbol(&mut self, name: &str, addr: *const c_void) {
        let Some(name) = self.c_string(name.as_bytes(), "symbol name") else {
            return;
        };
        self.prepare();
        let before = self.diagnostics().len();
        // SAFETY: the state is live and prepared (its symbol table exists); `name` is
        // NUL-terminated and copied; `addr` is only recorded here, its uses are the caller's
        // contract.
        let ret = unsafe {
            let _guard = lock();
            tcc_add_symbol(self.state.as_ptr(), name.as_ptr(), addr)
        };
        let _ = self.finish(ret, before, || {
            format!("cannot add symbol '{}'", name.to_string_lossy())
        });
    }

    /// Applies command-line options, as `tcc` parses them (`-std=c11`, `-O2`, `-I…`, `-D…`,
    /// `-nostdinc`, `-nostdlib`, `-Wl,…`, …). A rejected option makes the next fallible call
    /// fail with TinyCC's diagnostic.
    pub fn set_options(&mut self, options: &str) {
        let Some(options) = self.c_string(options.as_bytes(), "options") else {
            return;
        };
        let before = self.diagnostics().len();
        // SAFETY: the state is live; `options` is NUL-terminated and copied.
        let ret = unsafe {
            let _guard = lock();
            tcc_set_options(self.state.as_ptr(), options.as_ptr())
        };
        let _ = self.finish(ret, before, || {
            format!("invalid options '{}'", options.to_string_lossy())
        });
    }

    /// Compiles C source held in memory; diagnostics name it `<string>`.
    ///
    /// # Errors
    /// The source does not compile (the diagnostics carry `<string>:<line>:`), or it holds a
    /// NUL byte.
    pub fn compile_string(&mut self, source: &str) -> Result<(), Error> {
        let source = self.c_string_or_err(source.as_bytes(), "source")?;
        self.prepare();
        self.check()?;
        let before = self.diagnostics().len();
        // SAFETY: the state is live and prepared; `source` is NUL-terminated.
        let ret = unsafe {
            let _guard = lock();
            tcc_compile_string(self.state.as_ptr(), source.as_ptr())
        };
        self.finish(ret, before, || "the source does not compile".to_owned())
    }

    /// Adds a file by its type: C source (`.c`), assembly, object, archive, shared library or
    /// linker script.
    ///
    /// # Errors
    /// The file cannot be read, does not compile or is not a supported type.
    pub fn add_file(&mut self, path: &Path) -> Result<(), Error> {
        let path = self.c_string_or_err(path.as_os_str().as_bytes(), "file path")?;
        self.prepare();
        self.check()?;
        let before = self.diagnostics().len();
        // SAFETY: the state is live and prepared; `path` is NUL-terminated.
        let ret = unsafe {
            let _guard = lock();
            tcc_add_file(self.state.as_ptr(), path.as_ptr())
        };
        self.finish(ret, before, || {
            format!("cannot add file '{}'", path.to_string_lossy())
        })
    }

    /// Links everything added into executable memory of this process.
    ///
    /// # Errors
    /// An earlier call failed, a symbol is undefined, or memory cannot be allocated or
    /// protected.
    pub fn relocate(mut self) -> Result<Image, Error> {
        self.prepare();
        self.check()?;
        let before = self.diagnostics().len();
        // SAFETY: the state is live, prepared and never relocated before (`self` is consumed).
        let ret = unsafe {
            let _guard = lock();
            tcc_relocate(self.state.as_ptr())
        };
        self.finish(ret, before, || "relocation failed".to_owned())?;
        let compiler = ManuallyDrop::new(self);
        // SAFETY: the state is live; after the callback is unregistered nothing refers to the
        // diagnostics list, which `new` allocated with `Box`.
        unsafe {
            {
                let _guard = lock();
                tcc_set_error_func(compiler.state.as_ptr(), ptr::null_mut(), None);
            }
            drop(Box::from_raw(compiler.diagnostics.as_ptr()));
        }
        Ok(Image {
            state: compiler.state,
        })
    }

    /// The diagnostics collected so far.
    const fn diagnostics(&mut self) -> &mut Vec<String> {
        // SAFETY: the list is owned by `self` and live until drop; TinyCC writes it only during
        // libtcc calls, none of which runs while this borrow is held.
        unsafe { self.diagnostics.as_mut() }
    }

    /// Sets the output type and adds the platform's system paths, once.
    fn prepare(&mut self) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let system = &*SYSTEM_PATHS;
        let before = self.diagnostics().len();
        // SAFETY: the state is live and its output type unset; the paths are NUL-terminated and
        // copied.
        let ret = unsafe {
            let _guard = lock();
            let state = self.state.as_ptr();
            let ret = tcc_set_output_type(state, TCC_OUTPUT_MEMORY);
            for path in &system.include {
                tcc_add_sysinclude_path(state, path.as_ptr());
            }
            for path in &system.library {
                tcc_add_library_path(state, path.as_ptr());
            }
            ret
        };
        let _ = self.finish(ret, before, || "cannot set the output type".to_owned());
    }

    /// Fails with the diagnostics so far if any call has failed.
    fn check(&mut self) -> Result<(), Error> {
        if self.failed {
            return Err(self.error());
        }
        Ok(())
    }

    /// Maps a libtcc return code: a negative one fails the compiler, adding `what` when
    /// TinyCC reported nothing since `before` diagnostics.
    fn finish(
        &mut self,
        ret: c_int,
        before: usize,
        what: impl FnOnce() -> String,
    ) -> Result<(), Error> {
        if ret >= 0 {
            return Ok(());
        }
        self.failed = true;
        if self.diagnostics().len() == before {
            let message = what();
            self.diagnostics().push(message);
        }
        Err(self.error())
    }

    fn error(&mut self) -> Error {
        Error {
            diagnostics: self.diagnostics().clone(),
        }
    }

    /// `bytes` as a C string; a NUL byte in it fails the compiler.
    fn c_string_or_err(&mut self, bytes: &[u8], what: &str) -> Result<CString, Error> {
        self.c_string(bytes, what).ok_or_else(|| self.error())
    }

    /// `bytes` as a C string, or `None` after failing the compiler on a NUL byte.
    fn c_string(&mut self, bytes: &[u8], what: &str) -> Option<CString> {
        if let Ok(string) = CString::new(bytes) {
            return Some(string);
        }
        self.failed = true;
        self.diagnostics()
            .push(format!("the {what} contains a NUL byte"));
        None
    }

    /// Passes `path` to a libtcc path setter.
    fn path_call(
        &mut self,
        path: &Path,
        what: &str,
        setter: unsafe extern "C" fn(*mut TccState, *const c_char) -> c_int,
    ) {
        let Some(path) = self.c_string(path.as_os_str().as_bytes(), what) else {
            return;
        };
        let before = self.diagnostics().len();
        // SAFETY: the state is live; `path` is NUL-terminated and copied.
        let ret = unsafe {
            let _guard = lock();
            setter(self.state.as_ptr(), path.as_ptr())
        };
        let _ = self.finish(ret, before, || {
            format!("cannot add {what} '{}'", path.to_string_lossy())
        });
    }
}

impl Drop for Compiler {
    fn drop(&mut self) {
        // SAFETY: the state is live and dropped once; the diagnostics list was allocated with
        // `Box` and nothing refers to it once the state is gone.
        unsafe {
            {
                let _guard = lock();
                tcc_delete(self.state.as_ptr());
            }
            drop(Box::from_raw(self.diagnostics.as_ptr()));
        }
    }
}

/// Relocated code and data in executable memory of this process. Dropping it frees them:
/// function pointers and data addresses obtained from [`symbol`](Self::symbol) must not be
/// used after that.
pub struct Image {
    state: NonNull<TccState>,
}

// SAFETY: the relocated memory is plain process memory; `symbol` only reads the symbol table,
// under the process-wide lock, and `drop` runs once.
unsafe impl Send for Image {}
// SAFETY: as for `Send`; `&Image` permits nothing but locked symbol lookups.
unsafe impl Sync for Image {}

impl Image {
    /// The address of the global symbol `name` (a function or a variable) defined by the
    /// compiled code or added with [`Compiler::add_symbol`], or `None` when there is none.
    pub fn symbol(&self, name: &str) -> Option<*const c_void> {
        let name = CString::new(name).ok()?;
        // SAFETY: the state is live and relocated; `name` is NUL-terminated.
        let addr = unsafe {
            let _guard = lock();
            tcc_get_symbol(self.state.as_ptr(), name.as_ptr())
        };
        (!addr.is_null()).then_some(addr.cast_const())
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: the state is live and deleted once; this frees the relocated memory.
        unsafe {
            let _guard = lock();
            tcc_delete(self.state.as_ptr());
        }
    }
}

/// A failed compilation.
///
/// It holds every diagnostic TinyCC reported for the [`Compiler`], warnings included, in order
/// (`<file>:<line>: error: …`), followed by this crate's own message when TinyCC reported
/// nothing for the failing step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    diagnostics: Vec<String>,
}

impl Error {
    /// The diagnostics, in the order they were reported.
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    fn message(message: impl Into<String>) -> Self {
        Self {
            diagnostics: vec![message.into()],
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, diagnostic) in self.diagnostics.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            f.write_str(diagnostic)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

/// TinyCC's library directory, holding `include/` with its runtime headers; staged once per
/// process.
fn runtime_dir() -> Result<&'static CStr, Error> {
    static DIR: LazyLock<Result<CString, String>> = LazyLock::new(stage_runtime);
    DIR.as_deref().map_err(Error::message)
}

fn stage_runtime() -> Result<CString, String> {
    let dir = cache_root().join(format!("tcc-{COMMIT}"));
    stage_headers(&dir).map_err(|error| {
        format!(
            "cannot stage TinyCC's headers in {}: {error}",
            dir.display()
        )
    })?;
    CString::new(dir.into_os_string().into_vec())
        .map_err(|_| "TinyCC's header directory contains a NUL byte".to_owned())
}

/// `<user cache>/x2`, or `$TMPDIR/x2-<uid>` without a home directory.
fn cache_root() -> PathBuf {
    let non_empty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(base) = non_empty("XDG_CACHE_HOME").map(PathBuf::from)
        && base.is_absolute()
    {
        return base.join("x2");
    }
    if let Some(home) = non_empty("HOME").map(PathBuf::from) {
        let base = if cfg!(target_os = "macos") {
            home.join("Library").join("Caches")
        } else {
            home.join(".cache")
        };
        return base.join("x2");
    }
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("x2-{uid}"))
}

/// Writes [`HEADERS`] to `dir/include`, replacing (by rename) each file whose contents differ.
fn stage_headers(dir: &Path) -> io::Result<()> {
    let include = dir.join("include");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&include)?;
    for private in [dir, include.as_path()] {
        require_private(private)?;
    }
    for (name, contents) in HEADERS {
        let path = include.join(name);
        if fs::read(&path).is_ok_and(|current| current == contents) {
            continue;
        }
        let temporary = include.join(format!(".{name}.{}", std::process::id()));
        fs::write(&temporary, contents)?;
        fs::rename(&temporary, &path)?;
    }
    Ok(())
}

/// Fails unless `dir` is a directory (not a link) owned by the current user and writable by
/// no one else, so no other user can plant headers in it.
fn require_private(dir: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(dir)?;
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "not a directory owned and writable only by the current user",
        ));
    }
    Ok(())
}

/// The platform's system include and library directories, added after TinyCC's defaults.
struct SystemPaths {
    include: Vec<CString>,
    library: Vec<CString>,
}

/// Detected once per process.
static SYSTEM_PATHS: LazyLock<SystemPaths> = LazyLock::new(SystemPaths::detect);

fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

impl SystemPaths {
    /// The SDK's `usr/include` and `usr/lib`, the SDK being `$SDKROOT` or else what
    /// `xcrun -sdk macosx -show-sdk-path` prints.
    #[cfg(target_os = "macos")]
    fn detect() -> Self {
        let sdk = std::env::var_os("SDKROOT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(xcrun_sdk);
        let Some(sdk) = sdk else {
            return Self {
                include: Vec::new(),
                library: Vec::new(),
            };
        };
        Self {
            include: c_path(&sdk.join("usr").join("include"))
                .into_iter()
                .collect(),
            library: c_path(&sdk.join("usr").join("lib")).into_iter().collect(),
        }
    }

    /// The multiarch `/usr/include/<arch>-linux-gnu` (else `/usr/include`) and
    /// `/usr/lib/<arch>-linux-gnu` (else `/usr/lib64`), where they exist.
    #[cfg(not(target_os = "macos"))]
    fn detect() -> Self {
        let arch = std::env::consts::ARCH;
        let first_dir = |candidates: [PathBuf; 2]| {
            candidates
                .into_iter()
                .find(|path| path.is_dir())
                .and_then(|path| c_path(&path))
        };
        Self {
            include: first_dir([
                PathBuf::from(format!("/usr/include/{arch}-linux-gnu")),
                PathBuf::from("/usr/include"),
            ])
            .into_iter()
            .collect(),
            library: first_dir([
                PathBuf::from(format!("/usr/lib/{arch}-linux-gnu")),
                PathBuf::from("/usr/lib64"),
            ])
            .into_iter()
            .collect(),
        }
    }
}

/// The active macOS SDK as `xcrun` reports it.
#[cfg(target_os = "macos")]
fn xcrun_sdk() -> Option<PathBuf> {
    use std::ffi::OsStr;
    let output = std::process::Command::new("xcrun")
        .args(["-sdk", "macosx", "-show-sdk-path"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let path = output.stdout.trim_ascii();
    (output.status.success() && !path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}
