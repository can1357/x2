//! Builds the CPython C modules vendored under `capi/modules/` into extension files (ADR 0082).
//!
//! Each module is compiled with the system C compiler against `capi/include`, linked as
//! `<name><EXT_SUFFIX>` into `$OUT_DIR/lib-dynload` and copied to `<profile dir>/lib-dynload`,
//! where `vm::program::dynload_directory` finds it (else in `$OUT_DIR`, `BuildTree::dynload`).
//! No path of the build tree reaches the `vm` crate (`vm::program::BuildTree`). A module whose
//! external library is absent for the target is skipped with a warning, so importing it raises
//! `ModuleNotFoundError` as on a CPython built without it.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

/// An external C library a module links.
#[derive(Clone, Copy)]
enum Dep {
    /// OpenSSL 1.1.1 or later (`libssl`, `libcrypto`).
    OpenSsl,
    /// GNU readline or a compatible library (`readline/readline.h`, `libreadline`; macOS's is
    /// libedit).
    Readline,
    /// ncursesw or ncurses, with the `HAVE_*` results of CPython's curses checks.
    Curses,
    /// The curses panel library (`libpanelw` or `libpanel`).
    Panel,
    /// libmpdec 2.5 or later (`mpdecimal.h`, `libmpdec`), CPython's `--with-system-libmpdec`,
    /// else the copy CPython bundles under `_decimal/libmpdec`.
    Mpdec,
    /// The expat CPython bundles under `expat/` (2.9.0, the oracle's version).
    Expat,
    /// Tcl/Tk 8.5.12 or later (`tcl.h`, `tk.h` and their libraries), found as CPython's
    /// `configure` finds them.
    TclTk,
}

/// One extension module: its import name, its translation units under `capi/modules/` and
/// the libraries it links.
struct CModule {
    name: &'static str,
    sources: &'static [&'static str],
    deps: &'static [Dep],
}

/// The vendored modules.
const MODULES: &[CModule] = &[
    CModule {
        name: "_ssl",
        sources: &["_ssl.c"],
        deps: &[Dep::OpenSsl],
    },
    CModule {
        name: "readline",
        sources: &["readline.c"],
        deps: &[Dep::Readline],
    },
    CModule {
        name: "_curses",
        sources: &["_cursesmodule.c"],
        deps: &[Dep::Curses],
    },
    CModule {
        name: "_curses_panel",
        sources: &["_curses_panel.c"],
        deps: &[Dep::Curses, Dep::Panel],
    },
    CModule {
        name: "_decimal",
        sources: &["_decimal/_decimal.c"],
        deps: &[Dep::Mpdec],
    },
    CModule {
        name: "_elementtree",
        sources: &["_elementtree.c"],
        deps: &[Dep::Expat],
    },
    CModule {
        name: "_zoneinfo",
        sources: &["_zoneinfo.c"],
        deps: &[],
    },
    CModule {
        name: "xxsubtype",
        sources: &["xxsubtype.c"],
        deps: &[],
    },
    CModule {
        name: "_xxtestfuzz",
        sources: &["_xxtestfuzz/_xxtestfuzz.c", "_xxtestfuzz/fuzzer.c"],
        deps: &[],
    },
    CModule {
        name: "_tkinter",
        sources: &["_tkinter.c", "tkappinit.c"],
        deps: &[Dep::TclTk],
    },
    CModule {
        name: "_testmultiphase",
        sources: &["_testmultiphase.c"],
        deps: &[],
    },
    CModule {
        name: "_testsinglephase",
        sources: &["_testsinglephase.c"],
        deps: &[],
    },
];

/// How the target is compiled and linked.
struct Toolchain {
    cc: String,
    /// Flags selecting the target (`-arch` on macOS).
    target: Vec<String>,
    /// Flags turning objects into a loadable extension.
    link: Vec<String>,
    suffix: &'static str,
}

/// Compiler and linker flags a resolved dependency contributes.
#[derive(Default, Clone)]
pub(crate) struct Flags {
    pub(crate) cflags: Vec<String>,
    pub(crate) ldflags: Vec<String>,
}

/// Compiles every module whose dependencies resolve and publishes them beside the binaries.
pub fn build(root: &Path) {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    let dynload = out.join("lib-dynload");
    fs::create_dir_all(&dynload).expect("create $OUT_DIR/lib-dynload");
    let modules_dir = root.join("capi/modules");
    let include = root.join("capi/include");
    println!("cargo:rerun-if-changed={}/capi/modules", crate::ROOT);
    println!("cargo:rerun-if-changed={}/capi/include", crate::ROOT);
    for var in [
        "CC",
        "X2_OPENSSL_DIR",
        "OPENSSL_DIR",
        "TCLTK_CFLAGS",
        "TCLTK_LIBS",
        "PKG_CONFIG",
        "PKG_CONFIG_PATH",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let Some(toolchain) = toolchain() else {
        println!(
            "cargo:warning=C stdlib modules not built: the host cannot compile for this target"
        );
        return;
    };
    let work = out.join("cext");
    fs::create_dir_all(&work).expect("create $OUT_DIR/cext");
    let mut openssl: Option<Option<Flags>> = None;
    let mut readline: Option<Option<Flags>> = None;
    let mut curses: Option<Option<Flags>> = None;
    let mut panel: Option<Option<Flags>> = None;
    let mut mpdec: Option<Option<Flags>> = None;
    let mut expat: Option<Option<Flags>> = None;
    let mut tcltk: Option<Option<Flags>> = None;
    let mut jobs = Vec::new();
    for module in MODULES {
        let stale = dynload.join(format!("{}{}", module.name, toolchain.suffix));
        let mut flags = Flags::default();
        let mut missing = None;
        for dep in module.deps {
            let resolved = match dep {
                Dep::OpenSsl => openssl
                    .get_or_insert_with(|| find_openssl(&toolchain, &work))
                    .clone()
                    .map(static_openssl),
                Dep::Readline => readline
                    .get_or_insert_with(|| find_readline(&toolchain, &work))
                    .clone(),
                Dep::Curses => curses
                    .get_or_insert_with(|| find_curses(&toolchain, &work))
                    .clone(),
                Dep::Mpdec => mpdec
                    .get_or_insert_with(|| find_mpdec(&toolchain, &work, &modules_dir, &include))
                    .clone(),
                Dep::Expat => expat
                    .get_or_insert_with(|| bundled_expat(&toolchain, &work, &modules_dir, &include))
                    .clone(),
                Dep::TclTk => tcltk
                    .get_or_insert_with(|| find_tcltk(&toolchain, &work))
                    .clone(),
                Dep::Panel => {
                    let base = curses
                        .get_or_insert_with(|| find_curses(&toolchain, &work))
                        .clone();
                    panel
                        .get_or_insert_with(|| {
                            base.and_then(|base| find_panel(&toolchain, &work, &base))
                        })
                        .clone()
                }
            };
            match resolved {
                Some(found) => {
                    flags.cflags.extend(found.cflags);
                    flags.ldflags.extend(found.ldflags);
                }
                None => missing = Some(*dep),
            }
        }
        if let Some(dep) = missing {
            let _ = fs::remove_file(&stale);
            let what = match dep {
                Dep::OpenSsl => "OpenSSL 1.1.1+ not found (set X2_OPENSSL_DIR)",
                Dep::Readline => "readline (readline/readline.h, libreadline) not found",
                Dep::Curses => "ncursesw or ncurses not found",
                Dep::Panel => "the curses panel library (panelw or panel) not found",
                Dep::Mpdec => "no system libmpdec 2.5+ and the bundled libmpdec did not build",
                Dep::Expat => "the bundled expat did not build",
                Dep::TclTk => "Tcl/Tk 8.5.12+ not found (pkg-config, TCLTK_CFLAGS/TCLTK_LIBS)",
            };
            println!("cargo:warning={} not built: {what}", module.name);
            continue;
        }
        jobs.push((module, flags, stale));
    }
    thread::scope(|scope| {
        for (module, flags, target) in &jobs {
            let (toolchain, modules_dir, include, work) =
                (&toolchain, &modules_dir, &include, &work);
            scope.spawn(move || {
                build_module(toolchain, modules_dir, include, work, module, flags, target);
            });
        }
    });
    publish_beside_binaries(&out, &dynload);
}

/// Copies the built modules to `<profile dir>/lib-dynload` (`target/release/lib-dynload`
/// beside `target/release/x2`), where binaries look for them (`program::dynload_directory`;
/// `x2` computes the same directory from its own `OUT_DIR`). `OUT_DIR` is
/// `<profile dir>/build/vm-<hash>/out`, or `<profile dir>/build/vm/<hash>/out` in Cargo's newer
/// build-directory layout; another layout is reported and nothing is copied.
fn publish_beside_binaries(out: &Path, dynload: &Path) {
    let Some(profile) = out
        .ancestors()
        .skip(2)
        .take(2)
        .find(|directory| directory.file_name() == Some("build".as_ref()))
        .and_then(Path::parent)
    else {
        println!(
            "cargo:warning=C stdlib modules not published: no profile directory above {}",
            out.display()
        );
        return;
    };
    let published = profile.join("lib-dynload");
    if fs::create_dir_all(&published).is_err() {
        println!("cargo:warning=cannot create {}", published.display());
        return;
    }
    let Ok(entries) = fs::read_dir(dynload) else {
        return;
    };
    for entry in entries.flatten() {
        let source = entry.path();
        if source
            .extension()
            .is_some_and(|extension| extension == "so")
            && let Some(name) = source.file_name()
        {
            // Through a temporary name and a rename: a running x2 may have the old file mapped.
            let temporary = published.join(format!(".{}.tmp", name.to_string_lossy()));
            if fs::copy(&source, &temporary).is_err()
                || fs::rename(&temporary, published.join(name)).is_err()
            {
                println!("cargo:warning=cannot publish {}", source.display());
            }
        }
    }
}

/// The toolchain for the Cargo target, `None` when it cannot be built on this host.
fn toolchain() -> Option<Toolchain> {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    match (target_os.as_str(), target_arch.as_str()) {
        ("macos", "aarch64" | "x86_64") if cfg!(target_os = "macos") => Some(Toolchain {
            cc,
            target: vec![
                "-arch".to_owned(),
                if target_arch == "aarch64" {
                    "arm64"
                } else {
                    "x86_64"
                }
                .to_owned(),
            ],
            // Only the `PyInit_*` entry points (and `PyInitU_*`, PEP 489's punycoded names of
            // non-ASCII modules) are exported, so a statically linked library
            // neither stays whole nor fills the export trie dyld validates at load, and chained
            // fixups replace the rebase opcodes dyld would interpret one by one. Their libSystem
            // imports bind to the sub-libraries that define them, as `x2`'s do (ADR 0212), so
            // dyld does not search the umbrella's re-exports for each.
            link: {
                let mut link: Vec<String> = [
                    "-bundle",
                    "-undefined",
                    "dynamic_lookup",
                    "-Wl,-fixup_chains",
                    "-Wl,-dead_strip",
                    "-Wl,-exported_symbol,_PyInit_*",
                    "-Wl,-exported_symbol,_PyInitU_*",
                ]
                .map(str::to_owned)
                .to_vec();
                static STUBS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
                let stubs = STUBS.get_or_init(crate::libsystem::direct_stubs);
                if !stubs.is_empty() {
                    link.extend(stubs.iter().map(|stub| stub.display().to_string()));
                    link.push("-Wl,-dead_strip_dylibs".to_owned());
                }
                link
            },
            suffix: ".x2-315-darwin.so",
        }),
        ("linux", arch) if env::var("HOST") == env::var("TARGET") => Some(Toolchain {
            cc,
            target: Vec::new(),
            link: vec!["-shared".to_owned()],
            suffix: match arch {
                "x86_64" => ".x2-315-x86_64-linux-gnu.so",
                "aarch64" => ".x2-315-aarch64-linux-gnu.so",
                _ => return None,
            },
        }),
        _ => None,
    }
}

/// Runs `command`; its combined output on failure.
fn run(command: &mut Command) -> Result<(), String> {
    let output = command
        .output()
        .map_err(|error| format!("cannot run {command:?}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{command:?} failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// Locates an OpenSSL the target can link: `X2_OPENSSL_DIR`, `OPENSSL_DIR`, Homebrew's
/// `openssl@3`, then the compiler's default search paths. A candidate counts when a probe
/// program including `<openssl/ssl.h>` compiles and links against it.
fn find_openssl(toolchain: &Toolchain, work: &Path) -> Option<Flags> {
    let probe = work.join("openssl_probe.c");
    fs::write(
        &probe,
        "#include <openssl/ssl.h>\n#include <openssl/opensslv.h>\n\
         #if OPENSSL_VERSION_NUMBER < 0x10101000L\n#error OpenSSL 1.1.1 or later is required\n#endif\n\
         int main(void) { return OPENSSL_init_ssl(0, NULL) ? 0 : 1; }\n",
    )
    .expect("write the OpenSSL probe");
    let homebrew: &[&str] = if cfg!(target_os = "macos") {
        &["/opt/homebrew/opt/openssl@3", "/usr/local/opt/openssl@3"]
    } else {
        &[]
    };
    let mut prefixes = ["X2_OPENSSL_DIR", "OPENSSL_DIR"]
        .iter()
        .filter_map(|var| env::var_os(var).map(|dir| Some(PathBuf::from(dir))))
        .chain(homebrew.iter().map(|dir| Some(PathBuf::from(dir))))
        .chain([None]);
    prefixes.find_map(|prefix| {
        let flags = match &prefix {
            Some(dir) if dir.join("include/openssl/ssl.h").is_file() => Flags {
                cflags: vec![format!("-I{}", dir.join("include").display())],
                ldflags: vec![
                    format!("-L{}", dir.join("lib").display()),
                    "-lssl".to_owned(),
                    "-lcrypto".to_owned(),
                ],
            },
            Some(_) => return None,
            None => Flags {
                cflags: Vec::new(),
                ldflags: vec!["-lssl".to_owned(), "-lcrypto".to_owned()],
            },
        };
        run(Command::new(&toolchain.cc)
            .args(&toolchain.target)
            .args(&flags.cflags)
            .arg(&probe)
            .arg("-o")
            .arg(work.join("openssl_probe"))
            .args(&flags.ldflags))
        .ok()
        .map(|()| flags)
    })
}

/// On macOS, OpenSSL's static archives in place of `-lssl -lcrypto` for the `_ssl` module, when
/// both exist beside the libraries and hold the target architecture: the module then loads as
/// one image instead of three (Homebrew's dylibs are two more images to find, map, validate and
/// fix up; `import _ssl` took 53 M instructions with them and 30 M with the archives).
/// Elsewhere, or without the archives, `flags` as found.
fn static_openssl(mut flags: Flags) -> Flags {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return flags;
    }
    let Some(directory) = flags.ldflags.iter().find_map(|flag| flag.strip_prefix("-L")).map(PathBuf::from)
    else {
        return flags;
    };
    let archives = ["libssl.a", "libcrypto.a"].map(|name| directory.join(name));
    if !archives.iter().all(|path| path.is_file() && super::has_target_architecture(path)) {
        return flags;
    }
    flags.ldflags.retain(|flag| flag != "-lssl" && flag != "-lcrypto");
    flags.ldflags.extend(archives.iter().map(|path| path.display().to_string()));
    flags
}

/// Resolves OpenSSL for linking libcrypto into the vm crate (`internal:openssl`), reusing
/// [`find_openssl`]'s probe. `None` when the target cannot be compiled for here, or no
/// OpenSSL 1.1.1+ is found.
pub(crate) fn openssl_flags(work: &Path) -> Option<Flags> {
    let toolchain = toolchain()?;
    find_openssl(&toolchain, work)
}

/// The translation units of the bundled libmpdec (CPython's `LIBMPDEC_OBJS`).
const LIBMPDEC_SOURCES: [&str; 14] = [
    "basearith",
    "constants",
    "context",
    "convolute",
    "crt",
    "difradix2",
    "fnt",
    "fourstep",
    "io",
    "mpalloc",
    "mpdecimal",
    "numbertheory",
    "sixstep",
    "transpose",
];

/// Locates libmpdec 2.5 or later: Homebrew's `mpdecimal` (`/opt/homebrew`, `/usr/local`), then
/// the compiler's default search paths. A candidate counts when a program including
/// `<mpdecimal.h>` and calling `mpd_version()` compiles and links against it. Without one, the
/// bundled copy is compiled, as CPython's `configure --without-system-libmpdec` does.
fn find_mpdec(
    toolchain: &Toolchain,
    work: &Path,
    modules_dir: &Path,
    include: &Path,
) -> Option<Flags> {
    const PROLOGUE: &str = "#include <mpdecimal.h>\n\
         #if !defined(MPD_VERSION_HEX) || MPD_VERSION_HEX < 0x02050000\n\
         #error libmpdec 2.5 or later is required\n#endif\n";
    let mut candidates = Vec::new();
    if cfg!(target_os = "macos") {
        for prefix in ["/opt/homebrew/opt/mpdecimal", "/usr/local/opt/mpdecimal"] {
            let dir = PathBuf::from(prefix);
            if dir.join("include/mpdecimal.h").is_file() {
                candidates.push(Flags {
                    cflags: vec![format!("-I{}", dir.join("include").display())],
                    ldflags: vec![
                        format!("-L{}", dir.join("lib").display()),
                        "-lmpdec".to_owned(),
                    ],
                });
            }
        }
    }
    candidates.push(Flags {
        cflags: Vec::new(),
        ldflags: vec!["-lmpdec".to_owned()],
    });
    if let Some(found) = candidates.into_iter().find(|flags| {
        probe(
            toolchain,
            work,
            "mpdec",
            flags,
            true,
            PROLOGUE,
            "(void)mpd_version()",
        )
    }) {
        return Some(found);
    }
    match bundled_mpdec(toolchain, work, modules_dir, include) {
        Ok(flags) => Some(flags),
        Err(error) => {
            for line in error.lines() {
                println!("cargo:warning=  {line}");
            }
            None
        }
    }
}

/// Compiles the bundled libmpdec with CPython's `LIBMPDEC_CFLAGS` for the target (`universal`
/// on macOS, `uint128` elsewhere) and returns the flags that compile and link `_decimal`
/// against those objects.
fn bundled_mpdec(
    toolchain: &Toolchain,
    work: &Path,
    modules_dir: &Path,
    include: &Path,
) -> Result<Flags, String> {
    let source_dir = modules_dir.join("_decimal/libmpdec");
    let objects_dir = work.join("libmpdec");
    fs::create_dir_all(&objects_dir)
        .map_err(|error| format!("cannot create {}: {error}", objects_dir.display()))?;
    let mut cflags = vec![format!("-I{}", source_dir.display())];
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos") {
        cflags.push("-DUNIVERSAL=1".to_owned());
    } else {
        cflags.extend(["-DCONFIG_64=1", "-DANSI=1", "-DHAVE_UINT128_T=1"].map(str::to_owned));
    }
    let mut ldflags = Vec::with_capacity(LIBMPDEC_SOURCES.len());
    for name in LIBMPDEC_SOURCES {
        let object = objects_dir.join(format!("{name}.o"));
        run(Command::new(&toolchain.cc)
            .args(&toolchain.target)
            .args(["-std=c11", "-O2", "-fPIC", "-DNDEBUG"])
            .args(&cflags)
            .arg(format!("-I{}", include.display()))
            .arg("-c")
            .arg(source_dir.join(format!("{name}.c")))
            .arg("-o")
            .arg(&object))?;
        ldflags.push(object.display().to_string());
    }
    Ok(Flags { cflags, ldflags })
}

/// The translation units of the bundled expat (CPython's `LIBEXPAT_OBJS`).
const LIBEXPAT_SOURCES: [&str; 4] = ["xcs", "xmlparse", "xmlrole", "xmltok"];

/// Compiles the bundled expat for the target and returns the flags that compile a module
/// against its headers (with the `XML_DTD`/`XML_GE` features `expat/expat_config.h` builds it
/// with) and link those objects; `None`, with the compiler's output as warnings, on failure.
fn bundled_expat(
    toolchain: &Toolchain,
    work: &Path,
    modules_dir: &Path,
    include: &Path,
) -> Option<Flags> {
    let source_dir = modules_dir.join("expat");
    let objects_dir = work.join("expat");
    let cflags = vec![
        format!("-I{}", source_dir.display()),
        "-DXML_DTD=1".to_owned(),
        "-DXML_GE=1".to_owned(),
    ];
    let compiled = (|| -> Result<Vec<String>, String> {
        fs::create_dir_all(&objects_dir)
            .map_err(|error| format!("cannot create {}: {error}", objects_dir.display()))?;
        let mut objects = Vec::with_capacity(LIBEXPAT_SOURCES.len());
        for name in LIBEXPAT_SOURCES {
            let object = objects_dir.join(format!("{name}.o"));
            run(Command::new(&toolchain.cc)
                .args(&toolchain.target)
                .args(["-std=c11", "-O2", "-fPIC", "-DNDEBUG"])
                .arg(format!("-I{}", source_dir.display()))
                .arg(format!("-I{}", include.display()))
                .arg("-c")
                .arg(source_dir.join(format!("{name}.c")))
                .arg("-o")
                .arg(&object))?;
            objects.push(object.display().to_string());
        }
        Ok(objects)
    })();
    match compiled {
        Ok(ldflags) => Some(Flags { cflags, ldflags }),
        Err(error) => {
            for line in error.lines() {
                println!("cargo:warning=  {line}");
            }
            None
        }
    }
}

/// Whether `prologue` followed by a `main` running `body` compiles (and links, when `link`)
/// for the target with `flags`: autoconf's `AC_COMPILE_IFELSE`/`AC_LINK_IFELSE` over
/// `AC_LANG_PROGRAM`.
fn probe(
    toolchain: &Toolchain,
    work: &Path,
    name: &str,
    flags: &Flags,
    link: bool,
    prologue: &str,
    body: &str,
) -> bool {
    let source = work.join(format!("probe_{name}.c"));
    let program = format!("{prologue}\nint main(void) {{\n{body}\n;\nreturn 0;\n}}\n");
    if fs::write(&source, program).is_err() {
        return false;
    }
    let mut command = Command::new(&toolchain.cc);
    command
        .args(&toolchain.target)
        .args(&flags.cflags)
        .arg(&source);
    if link {
        command
            .arg("-o")
            .arg(work.join(format!("probe_{name}")))
            .args(&flags.ldflags);
    } else {
        command
            .arg("-c")
            .arg("-o")
            .arg(work.join(format!("probe_{name}.o")));
    }
    run(&mut command).is_ok()
}

/// Locates readline as CPython's `configure` does with `--with-readline=readline`
/// (`readline/readline.h` and `-lreadline`; on macOS the system libedit answers to both), else
/// as with `--with-readline=editline` (`editline/readline.h`, `-ledit`, `WITH_EDITLINE`; the
/// only readline headers on hosts with just libedit's development files, such as the Fedora
/// build box, whose CPython is built that way), and runs its readline checks, whose `HAVE_RL_*`
/// and `Py_RL_STARTUP_HOOK_TAKES_ARGS` results become `-D` flags.
fn find_readline(toolchain: &Toolchain, work: &Path) -> Option<Flags> {
    const CANDIDATES: [(&str, &str, Option<&str>); 2] = [
        (
            "#include <stdio.h>\n#include <readline/readline.h>\n#include <readline/history.h>\n",
            "-lreadline",
            None,
        ),
        (
            "#include <stdio.h>\n#include <editline/readline.h>\n",
            "-ledit",
            Some("-DWITH_EDITLINE=1"),
        ),
    ];
    let (includes, mut flags) = CANDIDATES.iter().find_map(|&(includes, library, define)| {
        let flags = Flags {
            cflags: define.map(str::to_owned).into_iter().collect(),
            ldflags: vec![library.to_owned()],
        };
        probe(
            toolchain,
            work,
            "readline",
            &flags,
            true,
            includes,
            "(void)readline(\"\")",
        )
        .then_some((includes, flags))
    })?;
    let declared = |symbol: &str| format!("#ifndef {symbol}\n(void) {symbol};\n#endif");
    let checks: [(&str, bool, String, &str); 10] = [
        (
            "HAVE_RL_COMPLETION_APPEND_CHARACTER",
            false,
            declared("rl_completion_append_character"),
            "",
        ),
        (
            "HAVE_RL_COMPLETION_SUPPRESS_APPEND",
            false,
            declared("rl_completion_suppress_append"),
            "",
        ),
        (
            "HAVE_RL_PRE_INPUT_HOOK",
            true,
            "void *x = rl_pre_input_hook; (void)x".to_owned(),
            "",
        ),
        (
            "HAVE_RL_COMPLETION_DISPLAY_MATCHES_HOOK",
            true,
            "void *x = rl_completion_display_matches_hook; (void)x".to_owned(),
            "",
        ),
        (
            "HAVE_RL_RESIZE_TERMINAL",
            true,
            "void *x = rl_resize_terminal; (void)x".to_owned(),
            "",
        ),
        (
            "HAVE_RL_COMPLETION_MATCHES",
            true,
            "void *x = rl_completion_matches; (void)x".to_owned(),
            "",
        ),
        (
            "HAVE_RL_CATCH_SIGNAL",
            false,
            declared("rl_catch_signals"),
            "",
        ),
        (
            "HAVE_RL_APPEND_HISTORY",
            true,
            "void *x = append_history; (void)x".to_owned(),
            "",
        ),
        (
            "HAVE_RL_COMPDISP_FUNC_T",
            false,
            "if (sizeof (rl_compdisp_func_t)) return 0".to_owned(),
            "",
        ),
        (
            "Py_RL_STARTUP_HOOK_TAKES_ARGS",
            false,
            "rl_startup_hook = test_hook_func".to_owned(),
            "extern int test_hook_func(const char *text, int state);\n",
        ),
    ];
    let mut defines = Vec::new();
    for (define, link, body, extra) in &checks {
        let prologue = format!("{includes}{extra}");
        if probe(toolchain, work, define, &flags, *link, &prologue, body) {
            defines.push(format!("-D{define}=1"));
        }
    }
    flags.cflags.extend(defines);
    Some(flags)
}

/// The curses headers CPython's `configure` checks for, in its order.
const CURSES_HEADERS: [&str; 9] = [
    "ncursesw/curses.h",
    "ncursesw/ncurses.h",
    "ncursesw/panel.h",
    "ncurses/curses.h",
    "ncurses/ncurses.h",
    "ncurses/panel.h",
    "curses.h",
    "ncurses.h",
    "panel.h",
];

/// CPython's `_CURSES_INCLUDES`: the curses header the `HAVE_*` header flags select.
const CURSES_INCLUDES: &str = "#define NCURSES_OPAQUE 0
#if defined(HAVE_NCURSESW_NCURSES_H)
#  include <ncursesw/ncurses.h>
#elif defined(HAVE_NCURSESW_CURSES_H)
#  include <ncursesw/curses.h>
#elif defined(HAVE_NCURSES_NCURSES_H)
#  include <ncurses/ncurses.h>
#elif defined(HAVE_NCURSES_CURSES_H)
#  include <ncurses/curses.h>
#elif defined(HAVE_NCURSES_H)
#  include <ncurses.h>
#elif defined(HAVE_CURSES_H)
#  include <curses.h>
#endif
";

/// The `HAVE_` macro autoconf derives from a header or function name.
fn have_macro(name: &str) -> String {
    let mut text = String::from("HAVE_");
    text.extend(name.chars().map(|character| {
        if character.is_ascii_alphanumeric() {
            character.to_ascii_uppercase()
        } else {
            '_'
        }
    }));
    text
}

/// Locates ncursesw or ncurses as CPython's `configure` does (headers, then `initscr` in no
/// library, `-lncursesw` or `-lncurses`; `-D_XOPEN_SOURCE_EXTENDED=1` on macOS, whose system
/// ncurses is wide) and runs its curses checks, whose results become `-D` flags.
fn find_curses(toolchain: &Toolchain, work: &Path) -> Option<Flags> {
    let mut flags = Flags::default();
    for header in CURSES_HEADERS {
        let name = header.replace(['/', '.'], "_");
        if probe(
            toolchain,
            work,
            &name,
            &Flags::default(),
            false,
            &format!("#include <{header}>"),
            "",
        ) {
            flags.cflags.push(format!("-D{}=1", have_macro(header)));
        }
    }
    let library = ["", "-lncursesw", "-lncurses"]
        .into_iter()
        .find(|library| {
            let candidate = Flags {
                cflags: Vec::new(),
                ldflags: (!library.is_empty())
                    .then(|| (*library).to_owned())
                    .into_iter()
                    .collect(),
            };
            probe(
                toolchain,
                work,
                "initscr",
                &candidate,
                true,
                "char initscr(void);",
                "return initscr()",
            )
        })?;
    if !library.is_empty() {
        flags.ldflags.push(library.to_owned());
    }
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos") {
        flags.cflags.push("-D_XOPEN_SOURCE_EXTENDED=1".to_owned());
    }
    let mut checks: Vec<(String, bool, String, String)> = vec![
        (
            "HAVE_NCURSESW".to_owned(),
            true,
            "cchar_t wcval;\nsetcchar(&wcval, L\"x\", A_NORMAL, 0, NULL);\nadd_wch(&wcval)"
                .to_owned(),
            String::new(),
        ),
        (
            "HAVE_TERM_H".to_owned(),
            false,
            String::new(),
            "#include <term.h>\n".to_owned(),
        ),
        (
            "MVWDELCH_IS_EXPRESSION".to_owned(),
            false,
            "int rtn;\nrtn = mvwdelch(0,0,0); (void)rtn".to_owned(),
            String::new(),
        ),
        (
            "WINDOW_HAS_FLAGS".to_owned(),
            false,
            "WINDOW *w;\nw->_flags = 0".to_owned(),
            String::new(),
        ),
    ];
    for function in [
        "is_pad",
        "is_term_resized",
        "resize_term",
        "resizeterm",
        "immedok",
        "syncok",
        "wchgat",
        "filter",
        "has_key",
        "typeahead",
        "use_env",
        "set_escdelay",
        "set_tabsize",
    ] {
        checks.push((
            have_macro(&format!("curses_{function}")),
            false,
            format!("#ifndef {function}\nvoid *x={function}; (void)x;\n#endif"),
            String::new(),
        ));
    }
    for variable in ["ESCDELAY", "TABSIZE"] {
        checks.push((
            have_macro(&format!("curses_{variable}")),
            false,
            format!("int x = {variable}; (void)x"),
            String::new(),
        ));
    }
    checks.push((
        "HAVE_CURSES_GETMOUSE".to_owned(),
        false,
        "MEVENT event; (void)getmouse(&event)".to_owned(),
        String::new(),
    ));
    let mut defines = Vec::new();
    for (define, link, body, extra) in &checks {
        let prologue = format!("{CURSES_INCLUDES}{extra}");
        if probe(toolchain, work, define, &flags, *link, &prologue, body) {
            defines.push(format!("-D{define}=1"));
        }
    }
    flags.cflags.extend(defines);
    Some(flags)
}

/// Locates the panel library for `curses` as CPython's `configure` does (`update_panels` in
/// no library, `-lpanelw` or `-lpanel`); the result adds only its own library.
fn find_panel(toolchain: &Toolchain, work: &Path, curses: &Flags) -> Option<Flags> {
    ["", "-lpanelw", "-lpanel"].into_iter().find_map(|library| {
        let mut candidate = curses.clone();
        if !library.is_empty() {
            candidate.ldflags.insert(0, library.to_owned());
        }
        probe(
            toolchain,
            work,
            "update_panels",
            &candidate,
            true,
            "char update_panels(void);",
            "return update_panels()",
        )
        .then(|| Flags {
            cflags: Vec::new(),
            ldflags: (!library.is_empty())
                .then(|| library.to_owned())
                .into_iter()
                .collect(),
        })
    })
}

/// The `pkg-config` queries CPython's `configure` tries for Tcl/Tk, in its order.
const TCLTK_QUERIES: [&str; 5] = [
    "tcl >= 8.5.12 tk >= 8.5.12",
    "tcl8.6 tk8.6",
    "tcl86 tk86",
    "tcl8.5 >= 8.5.12 tk8.5 >= 8.5.12",
    "tcl85 >= 8.5.12 tk85 >= 8.5.12",
];

/// The version check and link test of CPython's `configure` for Tcl/Tk.
const TCLTK_PROLOGUE: &str = "#include <tcl.h>
#include <tk.h>
#if defined(TK_HEX_VERSION)
#  if TK_HEX_VERSION < 0x0805020c
#    error \"Tk older than 8.5.12 not supported\"
#  endif
#endif
#if (TCL_MAJOR_VERSION < 8) || \\
    ((TCL_MAJOR_VERSION == 8) && (TCL_MINOR_VERSION < 5)) || \\
    ((TCL_MAJOR_VERSION == 8) && (TCL_MINOR_VERSION == 5) && (TCL_RELEASE_SERIAL < 12))
#  error \"Tcl older than 8.5.12 not supported\"
#endif
#if (TK_MAJOR_VERSION < 8) || \\
    ((TK_MAJOR_VERSION == 8) && (TK_MINOR_VERSION < 5)) || \\
    ((TK_MAJOR_VERSION == 8) && (TK_MINOR_VERSION == 5) && (TK_RELEASE_SERIAL < 12))
#  error \"Tk older than 8.5.12 not supported\"
#endif
";

/// Locates Tcl/Tk as CPython's `configure` does.
///
/// The flags are `TCLTK_CFLAGS` and `TCLTK_LIBS` when either is set, else those of the first of
/// configure's `pkg-config` queries that answers (`$PKG_CONFIG`, else `pkg-config`). The
/// candidate counts when a program with configure's version checks
/// calling `Tcl_Init` and `Tk_Init` compiles and links for the target; configure's
/// `-Wno-strict-prototypes -DWITH_APPINIT=1` are added.
fn find_tcltk(toolchain: &Toolchain, work: &Path) -> Option<Flags> {
    let cflags = env::var("TCLTK_CFLAGS");
    let libs = env::var("TCLTK_LIBS");
    let mut flags = if cflags.is_ok() || libs.is_ok() {
        Flags {
            cflags: words(&cflags.unwrap_or_default()),
            ldflags: words(&libs.unwrap_or_default()),
        }
    } else {
        let pkg_config = env::var("PKG_CONFIG").unwrap_or_else(|_| "pkg-config".to_owned());
        let query = |option: &str, modules: &str| {
            Command::new(&pkg_config)
                .args([option, modules])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| words(&String::from_utf8_lossy(&output.stdout)))
        };
        TCLTK_QUERIES.into_iter().find_map(|modules| {
            Some(Flags {
                cflags: query("--cflags", modules)?,
                ldflags: query("--libs", modules)?,
            })
        })?
    };
    if !probe(
        toolchain,
        work,
        "tcltk",
        &flags,
        true,
        TCLTK_PROLOGUE,
        "Tcl_Init(NULL);\nTk_Init(NULL)",
    ) {
        return None;
    }
    let appinit = ["-Wno-strict-prototypes", "-DWITH_APPINIT=1"];
    flags.cflags.extend(appinit.map(str::to_owned));
    Some(flags)
}

/// The whitespace-separated words of a flags string (`pkg-config` output, `TCLTK_CFLAGS`).
fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

/// Compiles `module`'s sources and links them into `target`. A failure is reported as cargo
/// warnings and leaves no `target`, so the import fails as for an absent library and the
/// workspace still builds.
fn build_module(
    toolchain: &Toolchain,
    modules_dir: &Path,
    include: &Path,
    work: &Path,
    module: &CModule,
    flags: &Flags,
    target: &Path,
) {
    if let Err(error) =
        compile_and_link(toolchain, modules_dir, include, work, module, flags, target)
    {
        let _ = fs::remove_file(target);
        println!("cargo:warning={} not built:", module.name);
        for line in error.lines() {
            println!("cargo:warning=  {line}");
        }
    }
}

/// The steps of [`build_module`]; the failing command's output on error.
fn compile_and_link(
    toolchain: &Toolchain,
    modules_dir: &Path,
    include: &Path,
    work: &Path,
    module: &CModule,
    flags: &Flags,
    target: &Path,
) -> Result<(), String> {
    let objects_dir = work.join(module.name);
    fs::create_dir_all(&objects_dir)
        .map_err(|error| format!("cannot create {}: {error}", objects_dir.display()))?;
    let mut objects = Vec::new();
    for (index, source) in module.sources.iter().enumerate() {
        let object = objects_dir.join(format!("{index}.o"));
        let compiled = run(Command::new(&toolchain.cc)
            .args(&toolchain.target)
            .args(["-std=c11", "-O2", "-g", "-fPIC", "-DNDEBUG"])
            .arg(format!("-I{}", modules_dir.join("shim").display()))
            .arg(format!("-I{}", modules_dir.display()))
            .arg(format!("-I{}", include.display()))
            .args(&flags.cflags)
            .arg("-c")
            .arg(modules_dir.join(source))
            .arg("-o")
            .arg(&object));
        compiled?;
        objects.push(object);
    }
    run(Command::new(&toolchain.cc)
        .args(&toolchain.target)
        .args(&objects)
        .args(&toolchain.link)
        .args(&flags.ldflags)
        .arg("-o")
        .arg(target))
}

/// The path of the shared libcrypto a program linked with `flags` loads, as the dynamic
/// loader reports it (`dladdr`); `None` when the probe cannot be built or run here.
pub(crate) fn libcrypto_path(work: &Path, flags: &Flags) -> Option<String> {
    let toolchain = toolchain()?;
    let probe = work.join("libcrypto_path.c");
    fs::write(
        &probe,
        // The function's address through `dlsym`: taking it directly could give the
        // executable's own PLT entry instead of the library's code.
        "#define _GNU_SOURCE\n#include <dlfcn.h>\n#include <stdio.h>\n#include <openssl/evp.h>\n\
         int main(void) {\n  Dl_info info;\n  void *found;\n  if (!EVP_sha256()) return 1;\n\
         found = dlsym(RTLD_DEFAULT, \"EVP_sha256\");\n\
         if (!found || !dladdr(found, &info) || !info.dli_fname) return 1;\n\
         puts(info.dli_fname);\n  return 0;\n}\n",
    )
    .ok()?;
    let program = work.join("libcrypto_path");
    let mut command = Command::new(&toolchain.cc);
    command.args(&toolchain.target).args(&flags.cflags).arg(&probe).arg("-o").arg(&program).args(&flags.ldflags);
    if cfg!(target_os = "linux") {
        command.arg("-ldl");
    }
    run(&mut command).ok()?;
    let output = Command::new(&program).output().ok()?;
    let path = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !path.is_empty()).then_some(path)
}
