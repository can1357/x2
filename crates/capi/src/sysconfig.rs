//! The `_sysconfigdata_<abiflags>_<platform>_<multiarch>` module: the build configuration
//! `sysconfig` reports, so build backends compile extensions against `capi/include`.
//!
//! `sysconfig._init_config_vars` imports the module named by `_get_sysconfigdata_name()`
//! (`_sysconfigdata__darwin_darwin` on macOS, `_sysconfigdata__linux_<multiarch>` on Linux) and
//! reads its `build_time_vars` dict. The values say: extensions end in
//! [`EXT_SUFFIX`](crate::dynload::EXT_SUFFIX), include `INCLUDEPY` (this checkout's
//! `capi/include`), link as bundles/shared objects that resolve the C API in the `x2`
//! executable (no `libpython`), and the runtime is a non-debug GIL build without `pymalloc`.
//! `SOABI_PLATFORM` tags the stable-ABI suffix `.abi3-<SOABI_PLATFORM>.so`, as in CPython
//! (ADR 0078).

use abi::Value;
use objects::{Gc, PyResult, Rt, dict, int, intern, string};
use std::path::Path;
use vm::VmThread;

use crate::dynload::{EXT_SUFFIX, MULTIARCH, SOABI};

/// The module name `sysconfig._get_sysconfigdata_name()` computes for x2.
#[cfg(target_os = "macos")]
pub const MODULE_NAME: &str = "_sysconfigdata__darwin_darwin";
/// The module name `sysconfig._get_sysconfigdata_name()` computes for x2.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const MODULE_NAME: &str = "_sysconfigdata__linux_x86_64-linux-gnu";
/// The module name `sysconfig._get_sysconfigdata_name()` computes for x2.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const MODULE_NAME: &str = "_sysconfigdata__linux_aarch64-linux-gnu";

/// `sys.platform` and `MACHDEP`.
#[cfg(target_os = "macos")]
const MACHDEP: &str = "darwin";
/// `sys.platform` and `MACHDEP`.
#[cfg(target_os = "linux")]
const MACHDEP: &str = "linux";

/// The linker flags that make a loadable extension (`LDSHARED` without the compiler).
#[cfg(target_os = "macos")]
const SHARED_FLAGS: &str = "-bundle -undefined dynamic_lookup";
/// The linker flags that make a loadable extension (`LDSHARED` without the compiler);
/// CPython's Linux `configure` adds `-pthread` to every compiler line.
#[cfg(target_os = "linux")]
const SHARED_FLAGS: &str = "-pthread -shared";

/// `CC` and `CXX`.
#[cfg(target_os = "macos")]
const COMPILERS: (&str, &str) = ("cc", "c++");
/// `CC` and `CXX`, with the `-pthread` of CPython's Linux `configure`.
#[cfg(target_os = "linux")]
const COMPILERS: (&str, &str) = ("cc -pthread", "c++ -pthread");

/// The target-architecture flag of compiler and linker lines (CPython's macOS `-arch`), so a
/// build started from x2 targets x2's architecture.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ARCH_FLAGS: &str = " -arch arm64";
/// The target-architecture flag of compiler and linker lines (CPython's macOS `-arch`), so a
/// build started from x2 targets x2's architecture.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const ARCH_FLAGS: &str = " -arch x86_64";
/// The target-architecture flag of compiler and linker lines (none on Linux).
#[cfg(target_os = "linux")]
const ARCH_FLAGS: &str = "";

/// `BASECFLAGS`, CPython's warning and overflow flags.
const BASE_CFLAGS: &str = "-fno-strict-overflow -Wsign-compare -Wunreachable-code";
/// `OPT`: extensions are built optimised and without assertions, as for CPython.
const OPT: &str = "-DNDEBUG -g -O3 -Wall";

/// `HOST_GNU_TYPE`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const HOST_GNU_TYPE: &str = "aarch64-apple-darwin";
/// `HOST_GNU_TYPE`.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const HOST_GNU_TYPE: &str = "x86_64-apple-darwin";
/// `HOST_GNU_TYPE`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const HOST_GNU_TYPE: &str = "x86_64-unknown-linux-gnu";
/// `HOST_GNU_TYPE`.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const HOST_GNU_TYPE: &str = "aarch64-unknown-linux-gnu";

/// String configuration values that do not depend on where x2 lives.
const STRINGS: &[(&str, &str)] = &[
    ("ABIFLAGS", ""),
    ("ABI_THREAD", ""),
    ("AR", "ar"),
    ("ARFLAGS", "rcs"),
    ("BASECFLAGS", BASE_CFLAGS),
    ("CC", COMPILERS.0),
    ("CCSHARED", "-fPIC"),
    ("CFLAGSFORSHARED", ""),
    ("CONFIG_ARGS", ""),
    ("CONFIGURE_CFLAGS", ""),
    ("CONFIGURE_LDFLAGS", ""),
    ("CPPFLAGS", ""),
    ("CXX", COMPILERS.1),
    ("EXE", ""),
    ("EXT_SUFFIX", EXT_SUFFIX),
    ("HOST_GNU_TYPE", HOST_GNU_TYPE),
    ("LDFLAGS", ""),
    ("LDLIBRARY", ""),
    ("LIBPYTHON", ""),
    ("LIBRARY", ""),
    ("LINKFORSHARED", ""),
    #[cfg(target_os = "macos")]
    ("MACOSX_DEPLOYMENT_TARGET", "11.0"),
    ("MACHDEP", MACHDEP),
    ("MULTIARCH", MULTIARCH),
    ("OPT", OPT),
    ("PY_CFLAGS", ""),
    ("PY_CFLAGS_NODIST", ""),
    ("PY_CORE_CFLAGS", ""),
    ("PY_CPPFLAGS", ""),
    ("PY_LDFLAGS", ""),
    ("PY_LDFLAGS_NODIST", ""),
    ("PY_STDMODULE_CFLAGS", ""),
    ("SHLIB_SUFFIX", ".so"),
    ("SOABI", SOABI),
    ("SOABI_PLATFORM", MULTIARCH),
    (
        "TZPATH",
        "/usr/share/zoneinfo:/usr/lib/zoneinfo:/usr/share/lib/zoneinfo:/etc/zoneinfo",
    ),
    ("VERSION", "3.15"),
];

/// Integer configuration values.
const INTEGERS: &[(&str, i64)] = &[
    ("ALT_SOABI", 0),
    // How `os.urandom` gets its bytes and whether `select.epoll` exists, as the oracle's
    // `configure` found them (`test_os`, `test_select` consult these).
    #[cfg(target_os = "linux")]
    ("HAVE_EPOLL", 1),
    ("HAVE_FORK", 1),
    #[cfg(target_os = "macos")]
    ("HAVE_GETENTROPY", 1),
    #[cfg(target_os = "linux")]
    ("HAVE_GETRANDOM_SYSCALL", 1),
    // The vendored `_ssl.c` is built with its default cipher selection (ADR 0082).
    ("PY_SSL_DEFAULT_CIPHERS", 1),
    ("Py_DEBUG", 0),
    ("Py_ENABLE_SHARED", 0),
    ("Py_GIL_DISABLED", 0),
    ("Py_STATS", 0),
    ("Py_TRACE_REFS", 0),
    ("SIZEOF_DOUBLE", 8),
    ("SIZEOF_INT", 4),
    ("SIZEOF_LONG", 8),
    ("SIZEOF_SIZE_T", 8),
    ("SIZEOF_VOID_P", 8),
    ("SIZEOF_WCHAR_T", 4),
    ("WITH_DOC_STRINGS", 1),
    #[cfg(target_os = "macos")]
    ("WITH_DYLD", 1),
    ("WITH_PYMALLOC", 0),
];

/// The repository checkout `x2` was built from (`vm::program::BuildTree`); `None` in test
/// binaries, which record none.
fn checkout_root() -> Option<&'static Path> {
    vm::program::build_tree().map(|tree| tree.checkout.as_path())
}

/// Path-valued configuration (the headers of this checkout, the executable's directory, the
/// patched pip wheel) and the compiler and linker lines that carry [`ARCH_FLAGS`].
///
/// `WHEEL_PKG_DIR` (where `ensurepip` looks for `pip-*.whl` before its bundled wheel) is
/// `target/wheels` when `tools/build_pip_wheel.py` has written a wheel there (ADR 0078).
fn paths() -> Vec<(&'static str, String)> {
    let checkout = checkout_root();
    let include = checkout.map_or_else(String::new, |root| {
        root.join("capi").join("include").display().to_string()
    });
    let bindir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .or_else(|| checkout.map(Path::to_path_buf))
        .unwrap_or_default()
        .display()
        .to_string();
    let cc_shared = format!("cc {SHARED_FLAGS}{ARCH_FLAGS}");
    let cxx_shared = format!("c++ {SHARED_FLAGS}{ARCH_FLAGS}");
    let wheels = checkout
        .map(|root| root.join("target").join("wheels"))
        .filter(|wheels| {
            std::fs::read_dir(wheels).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("pip-") && name.ends_with(".whl")
                })
            })
        });
    let mut values = vec![
        ("BINDIR", bindir.clone()),
        ("BLDSHARED", cc_shared.clone()),
        ("CFLAGS", format!("{BASE_CFLAGS} {OPT}{ARCH_FLAGS}")),
        ("CONFINCLUDEPY", include.clone()),
        ("INCLUDEPY", include),
        ("LDCXXSHARED", cxx_shared),
        ("LDSHARED", cc_shared),
        ("LIBDIR", bindir.clone()),
        ("LIBPL", bindir),
    ];
    if let Some(wheels) = wheels {
        values.push(("WHEEL_PKG_DIR", wheels.display().to_string()));
    }
    values
}

/// Creates the module: `build_time_vars`, a dict of every configuration value.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = string::from_str(&mut vm.rt, MODULE_NAME)?;
    let module = vm::module::new(&mut vm.rt, name)?;
    let module_value = module.value(&vm.rt);
    let vars = dict::new(&mut vm.rt)?;
    fill(&mut vm.rt, vars)?;
    let key = intern::intern_static(&mut vm.rt, "build_time_vars")?;
    let namespace = vm::module::namespace(module);
    dict::setitem(&mut vm.rt, namespace, key, vars)?;
    Ok(module_value)
}

/// Stores every configuration value into `vars` (a dict).
fn fill(rt: &mut Rt, vars: Value) -> PyResult<()> {
    let Some(table) = Gc::<dict::Dict>::downcast(vars) else {
        return Err(rt.raise(objects::Exc::SystemError, "dict::new returned a non-dict"));
    };
    for &(key, text) in STRINGS {
        let key = string::from_str(rt, key)?;
        let value = string::from_str(rt, text)?;
        dict::setitem(rt, table, key, value)?;
    }
    for (key, text) in paths() {
        let key = string::from_str(rt, key)?;
        let value = string::from_str(rt, &text)?;
        dict::setitem(rt, table, key, value)?;
    }
    for &(key, number) in INTEGERS {
        let key = string::from_str(rt, key)?;
        let value = int::from_i64(rt, number)?;
        dict::setitem(rt, table, key, value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_values_agree() {
        let suffix = STRINGS
            .iter()
            .find(|(key, _)| *key == "EXT_SUFFIX")
            .map(|(_, value)| *value);
        assert_eq!(suffix, Some(format!(".{SOABI}.so").as_str()));
        assert!(MODULE_NAME.ends_with(MULTIARCH));
        let platform = STRINGS
            .iter()
            .find(|(key, _)| *key == "SOABI_PLATFORM")
            .map(|(_, value)| *value);
        let stable = platform.map(|platform| format!(".abi3-{platform}.so"));
        assert_eq!(
            stable.as_deref(),
            crate::dynload::STABLE_SUFFIXES.first().copied()
        );
    }
}
