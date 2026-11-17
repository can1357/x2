//! Exported data of `cpython/pydebug.h`, `fileobject.h`, `cpython/pyctype.h` and the frozen
//! module tables: the deprecated `Py_*Flag` configuration globals, the file system encoding
//! globals, the ASCII character tables behind `Py_ISDIGIT`/`Py_TOLOWER`, and
//! `_PyImport_FrozenBootstrap/Stdlib/Test`.
//!
//! The flags mirror `sys.flags`; [`sync_flags`] writes them. `capi::init` calls it, and so does
//! any runtime code that lets C read them before the C API is bound (`ctypes.pythonapi`).

#![expect(
    clippy::used_underscore_items,
    reason = "CPython C API names start with an underscore"
)]

use core::ffi::{c_char, c_int};
use core::ptr::null;

use abi::Value;
use objects::{Rt, attribute, int, intern};

use crate::import::_frozen;

/// Declares exported `int` configuration flags.
macro_rules! flags {
    ($($name:ident,)*) => {
        $(
            #[doc = concat!("`", stringify!($name), "` (deprecated since 3.12): mirrors `sys.flags`.")]
            #[unsafe(no_mangle)]
            pub static mut $name: c_int = 0;
        )*
    };
}

flags! {
    Py_DebugFlag,
    Py_VerboseFlag,
    Py_QuietFlag,
    Py_InteractiveFlag,
    Py_InspectFlag,
    Py_OptimizeFlag,
    Py_NoSiteFlag,
    Py_BytesWarningFlag,
    Py_FrozenFlag,
    Py_IgnoreEnvironmentFlag,
    Py_DontWriteBytecodeFlag,
    Py_NoUserSiteDirectory,
    Py_UnbufferedStdioFlag,
    Py_HashRandomizationFlag,
    Py_IsolatedFlag,
}

/// `Py_UTF8Mode` (deprecated since 3.12): `sys.flags.utf8_mode`.
#[unsafe(no_mangle)]
pub static mut Py_UTF8Mode: c_int = 1;

/// `Py_HasFileSystemDefaultEncoding` (deprecated since 3.12): 0, the encoding is not fixed at
/// build time.
#[unsafe(no_mangle)]
pub static mut Py_HasFileSystemDefaultEncoding: c_int = 0;

/// `Py_FileSystemDefaultEncoding` (deprecated since 3.12): `"utf-8"`.
#[unsafe(no_mangle)]
pub static mut Py_FileSystemDefaultEncoding: *const c_char = c"utf-8".as_ptr();

/// `Py_FileSystemDefaultEncodeErrors` (deprecated since 3.12): `"surrogateescape"`.
#[unsafe(no_mangle)]
pub static mut Py_FileSystemDefaultEncodeErrors: *const c_char = c"surrogateescape".as_ptr();

/// The empty frozen-module table (a terminating entry only): x2 freezes no modules.
static mut EMPTY_FROZEN: [_frozen; 1] = [_frozen {
    name: null(),
    code: null(),
    size: 0,
    is_package: 0,
}];

/// `_PyImport_FrozenBootstrap`: the bootstrap frozen modules (none in x2).
#[unsafe(no_mangle)]
pub static mut _PyImport_FrozenBootstrap: *const _frozen = (&raw const EMPTY_FROZEN).cast();

/// `_PyImport_FrozenStdlib`: the frozen standard-library modules (none in x2).
#[unsafe(no_mangle)]
pub static mut _PyImport_FrozenStdlib: *const _frozen = (&raw const EMPTY_FROZEN).cast();

/// `_PyImport_FrozenTest`: the frozen test modules (none in x2).
#[unsafe(no_mangle)]
pub static mut _PyImport_FrozenTest: *const _frozen = (&raw const EMPTY_FROZEN).cast();

/// `PY_CTF_LOWER`.
const LOWER: u32 = 0x01;
/// `PY_CTF_UPPER`.
const UPPER: u32 = 0x02;
/// `PY_CTF_DIGIT`.
const DIGIT: u32 = 0x04;
/// `PY_CTF_SPACE`.
const SPACE: u32 = 0x08;
/// `PY_CTF_XDIGIT`.
const XDIGIT: u32 = 0x10;

/// The `PY_CTF_*` bits of one byte (ASCII only, as CPython's `Python/pyctype.c`).
const fn ctype_bits(byte: u8) -> u32 {
    match byte {
        b'a'..=b'f' => LOWER | XDIGIT,
        b'g'..=b'z' => LOWER,
        b'A'..=b'F' => UPPER | XDIGIT,
        b'G'..=b'Z' => UPPER,
        b'0'..=b'9' => DIGIT | XDIGIT,
        b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => SPACE,
        _ => 0,
    }
}

/// Builds `_Py_ctype_table`.
const fn ctype_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        table[byte] = ctype_bits(byte as u8);
        byte += 1;
    }
    table
}

/// Builds `_Py_ctype_tolower` (`upper` false) or `_Py_ctype_toupper`.
const fn case_table(upper: bool) -> [u8; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let b = byte as u8;
        table[byte] = if upper {
            b.to_ascii_uppercase()
        } else {
            b.to_ascii_lowercase()
        };
        byte += 1;
    }
    table
}

/// `_Py_ctype_table`: the `PY_CTF_*` class bits of every byte (ASCII classes only).
#[unsafe(no_mangle)]
pub static _Py_ctype_table: [u32; 256] = ctype_table();

/// `_Py_ctype_tolower`: ASCII lower-casing of every byte.
#[unsafe(no_mangle)]
pub static _Py_ctype_tolower: [u8; 256] = case_table(false);

/// `_Py_ctype_toupper`: ASCII upper-casing of every byte.
#[unsafe(no_mangle)]
pub static _Py_ctype_toupper: [u8; 256] = case_table(true);

/// `sys.flags.<name>` as a C int; 0 when unavailable.
fn flag(rt: &mut Rt, flags: Value, name: &'static str) -> c_int {
    let Ok(key) = intern::intern_static(rt, name) else {
        rt.clear_exception();
        return 0;
    };
    match attribute::getattr_opt(rt, flags, key) {
        Ok(Some(value)) if value.is_bool() => c_int::from(value.as_bool()),
        Ok(Some(value)) => int::to_i64(value)
            .and_then(|n| c_int::try_from(n).ok())
            .unwrap_or(0),
        Ok(None) => 0,
        Err(_) => {
            rt.clear_exception();
            0
        }
    }
}

/// True when the environment variable `name` is set and not empty.
fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Writes the `Py_*Flag` globals from `sys.flags`; never fails and leaves nothing pending
/// (nothing is written when `sys` is unavailable or an exception is pending on entry).
pub fn sync_flags(rt: &mut Rt) {
    if rt.is_pending() {
        return;
    }
    let flags = rt.import_module("sys").and_then(|sys| {
        let name = intern::intern_static(rt, "flags")?;
        attribute::getattr(rt, sys, name)
    });
    let Ok(flags) = flags else {
        rt.clear_exception();
        return;
    };
    let values = [
        flag(rt, flags, "debug"),
        flag(rt, flags, "verbose"),
        flag(rt, flags, "quiet"),
        flag(rt, flags, "interactive"),
        flag(rt, flags, "inspect"),
        flag(rt, flags, "optimize"),
        flag(rt, flags, "no_site"),
        flag(rt, flags, "bytes_warning"),
        flag(rt, flags, "ignore_environment"),
        flag(rt, flags, "dont_write_bytecode"),
        flag(rt, flags, "no_user_site"),
        flag(rt, flags, "hash_randomization"),
        flag(rt, flags, "isolated"),
        flag(rt, flags, "utf8_mode"),
    ];
    let [
        debug,
        verbose,
        quiet,
        interactive,
        inspect,
        optimize,
        no_site,
        bytes_warning,
        ignore_environment,
        dont_write_bytecode,
        no_user_site,
        hash_randomization,
        isolated,
        utf8_mode,
    ] = values;
    let unbuffered = c_int::from(ignore_environment == 0 && env_set("PYTHONUNBUFFERED"));
    // SAFETY: the globals are plain C ints written on the interpreter thread; C code only reads
    // them.
    unsafe {
        Py_DebugFlag = debug;
        Py_VerboseFlag = verbose;
        Py_QuietFlag = quiet;
        Py_InteractiveFlag = interactive;
        Py_InspectFlag = inspect;
        Py_OptimizeFlag = optimize;
        Py_NoSiteFlag = no_site;
        Py_BytesWarningFlag = bytes_warning;
        Py_IgnoreEnvironmentFlag = ignore_environment;
        Py_DontWriteBytecodeFlag = dont_write_bytecode;
        Py_NoUserSiteDirectory = no_user_site;
        Py_HashRandomizationFlag = hash_randomization;
        Py_IsolatedFlag = isolated;
        Py_UTF8Mode = utf8_mode;
        Py_UnbufferedStdioFlag = unbuffered;
    }
}

#[cfg(test)]
mod tests {
    use super::{_Py_ctype_table, _Py_ctype_tolower, _Py_ctype_toupper};

    #[test]
    fn ctype_tables_match_cpython() {
        // Spot values of CPython 3.15.2's tables (read with ctypes from the oracle).
        assert_eq!(_Py_ctype_table[usize::from(b'\t')], 8);
        assert_eq!(_Py_ctype_table[usize::from(b' ')], 8);
        assert_eq!(_Py_ctype_table[usize::from(b'0')], 20);
        assert_eq!(_Py_ctype_table[usize::from(b'A')], 18);
        assert_eq!(_Py_ctype_table[usize::from(b'G')], 2);
        assert_eq!(_Py_ctype_table[usize::from(b'a')], 17);
        assert_eq!(_Py_ctype_table[usize::from(b'z')], 1);
        assert_eq!(_Py_ctype_table[0xe9], 0);
        assert_eq!(_Py_ctype_tolower[usize::from(b'Q')], b'q');
        assert_eq!(_Py_ctype_tolower[0xc9], 0xc9);
        assert_eq!(_Py_ctype_toupper[usize::from(b'q')], b'Q');
    }
}
