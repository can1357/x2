//! Shared libraries of optional native modules, opened on first use (`dlopen`), not linked.
//!
//! CPython builds those modules as extension modules, so a process that never imports them
//! never loads (nor relocates) their libraries.
//!
//! `build.rs` decides per library: on Linux, when it finds the shared library, it sets
//! `cfg(x2_dlopen_<name>)` and the library's run-time name (`X2_<NAME>_LIBRARY`); elsewhere
//! (macOS, whose system libraries live in the shared cache) the functions are linked.
//! [`system_functions!`] declares a library's functions once for both.

#[cfg(target_os = "linux")]
use core::ffi::{CStr, c_void};
#[cfg(target_os = "linux")]
use std::ffi::CString;

/// An opened library, kept for the rest of the process.
#[cfg(target_os = "linux")]
pub struct Library(*mut c_void);

// SAFETY: a `dlopen` handle is valid on every thread and the library is never closed.
#[cfg(target_os = "linux")]
unsafe impl Send for Library {}
// SAFETY: as above; lookups through the handle are thread-safe (`dlsym`).
#[cfg(target_os = "linux")]
unsafe impl Sync for Library {}

/// The message of the last `dlopen`/`dlsym` failure on this thread.
#[cfg(target_os = "linux")]
fn last_error(fallback: &str) -> String {
    // SAFETY: `dlerror` returns null or a NUL-terminated message valid until the next call.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        fallback.to_owned()
    } else {
        // SAFETY: as above.
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(target_os = "linux")]
impl Library {
    /// Opens the shared library `name` (a run-time name such as `libdb-5.3.so`), resolving all
    /// its symbols now; `dlerror`'s message when it cannot.
    pub fn open(name: &str) -> Result<Self, String> {
        let file = CString::new(name).map_err(|_| format!("{name}: embedded null byte"))?;
        // SAFETY: `file` is NUL-terminated; the library's initialisers are the system's.
        let handle = unsafe { libc::dlopen(file.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(last_error(name));
        }
        Ok(Self(handle))
    }

    /// The function `symbol` of the library as a `T`.
    ///
    /// # Safety
    /// `T` is an `unsafe extern "C" fn` pointer type matching the C declaration of `symbol`.
    pub unsafe fn function<T: Copy>(&self, symbol: &CStr) -> Result<T, String> {
        // SAFETY: the handle is open and `symbol` is NUL-terminated.
        let address = unsafe { libc::dlsym(self.0, symbol.as_ptr()) };
        if address.is_null() {
            return Err(last_error(&symbol.to_string_lossy()));
        }
        // SAFETY: the caller's contract: `T` is a function pointer of the symbol's type, the
        // size of a data pointer.
        Ok(unsafe { core::mem::transmute_copy::<*mut c_void, T>(&address) })
    }
}

/// Declares the C functions of one system library, in the calling module: with
/// `cfg($dlopen)`, wrappers of the same names and signatures that open the library named by
/// the build-time variable `$variable` on first use; otherwise an `extern` block carrying the
/// leading attributes (`#[link(name = "z")]`, or none when `build.rs` links the library).
/// A leading `@variadic fn ... => accessor` declaration exposes the resolved C-variadic pointer
/// through `accessor()` under `cfg($dlopen)` because a Rust wrapper cannot forward `...`.
/// Also defines `load_system_library()`, which a module's `init` calls under `cfg($dlopen)` to
/// fail its import when the library cannot be opened; `$library` names it in messages.
macro_rules! system_functions {
    (
        $(#[$block:meta])*
        library = $library:literal, dlopen = $dlopen:meta, variable = $variable:literal;
        $(@variadic $raw_vis:vis fn $raw:ident($($raw_arg:ident: $raw_ty:ty),+, ...) -> $raw_ret:ty
            => $accessor:ident;)?
        $( $(#[$meta:meta])* $vis:vis fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?; )*
    ) => {
        #[cfg(not($dlopen))]
        $(#[$block])*
        unsafe extern "C" {
            $($raw_vis fn $raw($($raw_arg: $raw_ty),+, ...) -> $raw_ret;)?
            $( $(#[$meta])* $vis fn $name($($arg: $ty),*) $(-> $ret)?; )*
        }

        /// The library's functions, resolved together.
        #[cfg($dlopen)]
        #[allow(
            non_snake_case,
            reason = "fields carry the C names; `expect` would fail for all-snake-case libraries"
        )]
        struct SystemFunctions {
            $($raw: unsafe extern "C" fn($($raw_ty),+, ...) -> $raw_ret,)?
            $( $name: unsafe extern "C" fn($($ty),*) $(-> $ret)?, )*
        }

        /// The library opened on first use; why it cannot be.
        #[cfg($dlopen)]
        static SYSTEM_FUNCTIONS: std::sync::LazyLock<Result<SystemFunctions, String>> =
            std::sync::LazyLock::new(|| {
                // `option_env!`: rustdoc compiles the crate without the build script's variables.
                let name = option_env!($variable)
                    .ok_or(concat!($library, " was not found at build time"))?;
                let library = $crate::stdlib::system_library::Library::open(name)?;
                // SAFETY: each field's type is the C declaration of the function of its name.
                unsafe {
                    Ok(SystemFunctions {
                        $($raw: $crate::stdlib::system_library::system_functions!(
                            @resolve library, $raw
                        )?,)?
                        $($name: $crate::stdlib::system_library::system_functions!(
                            @resolve library, $name
                        )?,)*
                    })
                }
            });

        /// Opens the library once; why it cannot be.
        #[cfg($dlopen)]
        pub(super) fn load_system_library() -> Result<(), &'static str> {
            SYSTEM_FUNCTIONS.as_ref().map(|_| ()).map_err(String::as_str)
        }

        $(
            #[cfg($dlopen)]
            #[inline]
            fn $accessor() -> unsafe extern "C" fn($($raw_ty),+, ...) -> $raw_ret {
                SYSTEM_FUNCTIONS
                    .as_ref()
                    .expect(concat!($library, " opens when its module is imported"))
                    .$raw
            }
        )?

        $(
            $(#[$meta])*
            #[cfg($dlopen)]
            #[inline]
            #[allow(
                non_snake_case,
                reason = "the C function's own name; `expect` would fail for snake-case ones"
            )]
            $vis unsafe extern "C" fn $name($($arg: $ty),*) $(-> $ret)? {
                let functions = SYSTEM_FUNCTIONS
                    .as_ref()
                    .expect(concat!($library, " opens when its module is imported"));
                // SAFETY: the caller's contract is the C function's.
                unsafe { (functions.$name)($($arg),*) }
            }
        )*
    };
    (@resolve $library:ident, $name:ident) => {
        $library.function(
            ::core::ffi::CStr::from_bytes_with_nul(
                concat!(stringify!($name), "\0").as_bytes(),
            )
            .expect("a NUL-terminated symbol name"),
        )
    };
}

pub(crate) use system_functions;
