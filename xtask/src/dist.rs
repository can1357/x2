//! `cargo x dist [--out DIR] [--wheel-index URL]`: a relocatable x2 installation (ADR 0176).
//!
//! Builds the release `x2` and assembles `<out>/x2-<version>-<os>-<arch>/` and a `.tar.gz` of
//! it (`<out>` defaults to `target/dist`):
//!
//! ```text
//! bin/x2                          the release binary (python, python3, python3.15 link)
//! lib/python3.15/                  the pinned standard library the binary was built against,
//!                                  without bytecode caches, installed packages and CPython's
//!                                  build artifacts (its C modules, `config-3.15-*`,
//!                                  `_sysconfigdata_*`, `build-details.json`, the installer's
//!                                  `EXTERNALLY-MANAGED`)
//! lib/x2/lib-dynload/         x2's C standard-library modules (ADR 0082)
//! lib/x2/bootstrap-digest     the landmark: the copy's importlib bootstrap digest
//! include/python3.15/              `capi/include`
//! LICENSE.txt                      x2's licence, what the PSF licence covers and the TinyCC
//!                                  commit linked into the binary
//! LICENSE-TinyCC.txt               TinyCC's licence (LGPL-2.1), `crates/tcc/tinycc/COPYING`
//! pip.conf                         with --wheel-index: pip's site configuration naming x2's
//!                                  wheel index (ADR 0177)
//! ```
//!
//! The binary finds this layout from its own location (`vm::program::Install`).

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::bootstrap_digest::bootstrap_digest;
use crate::process::{Failure, Profile, Warnings, build_x2, describe, root, run};

const USAGE: &str = "usage: cargo x dist [--out DIR] [--wheel-index URL]";

/// The names `bin/` gives the binary besides `x2`: the ones `venv`, build tools and users
/// look for in a CPython installation.
const ALIASES: [&str; 3] = ["python", "python3", "python3.15"];

/// `cargo x dist [--out DIR] [--wheel-index URL]`.
pub fn run_command(args: &[String]) -> Result<(), Failure> {
    let mut out = root().join("target").join("dist");
    let mut wheel_index = None;
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        match (flag.as_str(), tail) {
            ("--help" | "-h", _) => {
                println!("{USAGE}");
                return Ok(());
            }
            ("--out", [dir, tail @ ..]) => {
                out = env::current_dir()
                    .map_err(|err| {
                        Failure::new(format!("cannot read the current directory: {err}"))
                    })?
                    .join(dir);
                rest = tail;
            }
            ("--wheel-index", [url, tail @ ..]) => {
                wheel_index = Some(url.as_str());
                rest = tail;
            }
            _ => return Err(Failure::new(USAGE)),
        }
    }
    let x2 = build_x2(Profile::Release, Warnings::Allow)?;
    let (stdlib, dynload) = binary_directories(&x2)?;
    let name = format!(
        "x2-{}-{}-{}",
        env!("CARGO_PKG_VERSION"),
        env::consts::OS,
        env::consts::ARCH
    );
    let prefix = out.join(&name);
    if prefix.exists() {
        fs::remove_dir_all(&prefix).map_err(|err| io_failure("remove", &prefix, &err))?;
    }
    let bin = prefix.join("bin");
    create_dir(&bin)?;
    copy_file(&x2, &bin.join("x2"))?;
    for alias in ALIASES {
        let link = bin.join(alias);
        std::os::unix::fs::symlink("x2", &link).map_err(|err| io_failure("link", &link, &err))?;
    }
    let library = prefix.join("lib").join("python3.15");
    copy_tree(&stdlib, &library, &keep_stdlib_entry)?;
    remove_if_empty(&library.join("lib-dynload"))?;
    let own = prefix.join("lib").join("x2");
    copy_tree(&dynload, &own.join("lib-dynload"), &|_| true)?;
    copy_tree(
        &root().join("capi").join("include"),
        &prefix.join("include").join("python3.15"),
        &|_| true,
    )?;
    let digest = bootstrap_digest(&library).map_err(|err| io_failure("hash", &library, &err))?;
    write(&own.join("bootstrap-digest"), &format!("{digest}\n"))?;
    write(&prefix.join("LICENSE.txt"), &licence()?)?;
    copy_file(
        &root().join("crates/tcc/tinycc/COPYING"),
        &prefix.join("LICENSE-TinyCC.txt"),
    )?;
    if let Some(url) = wheel_index {
        write(&prefix.join("pip.conf"), &pip_configuration(url))?;
    }
    let archive = out.join(format!("{name}.tar.gz"));
    // macOS tar stores extended attributes as `._<name>` entries unless COPYFILE_DISABLE is
    // set; extracted, they would land beside every file (venv copies `._activate`).
    run(Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&out)
        .arg(&name))?;
    println!("{}\n{}", prefix.display(), archive.display());
    Ok(())
}

/// The standard library `x2` runs against and the directory of its C modules, as the binary
/// itself reports them (its build-time pin, and `vm::program::dynload_directory`: the
/// `lib-dynload` entry of `sys.path` that is not the standard library's).
fn binary_directories(x2: &Path) -> Result<(PathBuf, PathBuf), Failure> {
    let mut command = Command::new(x2);
    command.env_remove("X2_STDLIB").args([
        "-I",
        "-S",
        "-c",
        "import os, sys\n\
         stdlib = sys._stdlib_dir\n\
         print(stdlib)\n\
         print(*(entry for entry in sys.path if os.path.basename(entry) == 'lib-dynload'\n\
                 and os.path.realpath(os.path.dirname(entry)) != stdlib), sep='\\n')",
    ]);
    let shown = describe(&command);
    let output = command
        .output()
        .map_err(|err| Failure::new(format!("cannot run `{shown}`: {err}")))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    match (output.status.success(), lines.next(), lines.next()) {
        (true, Some(stdlib), Some(dynload)) if !dynload.is_empty() => {
            Ok((PathBuf::from(stdlib), PathBuf::from(dynload)))
        }
        _ => Err(Failure::new(format!(
            "`{shown}` did not name the standard library and x2's C module directory:\n{text}{}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

/// Whether `relative` (a path below the pinned standard library) belongs in the copy.
fn keep_stdlib_entry(relative: &Path) -> bool {
    let Some(first) = relative.iter().next().map(|part| part.to_string_lossy()) else {
        return true;
    };
    let last = relative
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let bytecode = relative
        .extension()
        .is_some_and(|extension| extension == "pyc");
    if bytecode || relative.iter().any(|part| part == "__pycache__") {
        return false;
    }
    let top_level = relative.parent() == Some(Path::new(""));
    match first.as_ref() {
        "site-packages" => top_level || relative == Path::new("site-packages/README.txt"),
        "lib-dynload" => top_level || !last.contains(".cpython-"),
        _ if top_level => {
            !(first.starts_with("config-")
                || first.starts_with("_sysconfigdata_")
                || first.starts_with("_sysconfig_vars_")
                || first == "build-details.json"
                || first == "EXTERNALLY-MANAGED")
        }
        _ => true,
    }
}

/// The installation's `pip.conf` for x2's wheel index at `url` (ADR 0177): pip reads it as
/// its site configuration, and `venv` copies it into the environments the installation
/// creates. A wheel built for x2 is preferred over a newer source distribution, which would
/// otherwise be built on every install.
fn pip_configuration(url: &str) -> String {
    format!(
        "# x2's wheel index (ADR 0177); `x2 -m venv` copies this file into new environments.\n\
         [global]\n\
         extra-index-url = {url}\n\
         prefer-binary = true\n"
    )
}

/// The installation's `LICENSE.txt`.
fn licence() -> Result<String, Failure> {
    let pin_file = root().join("corpus/ORACLE");
    let pin = fs::read_to_string(&pin_file).map_err(|err| io_failure("read", &pin_file, &err))?;
    let tinycc_file = root().join("crates/tcc/TINYCC_COMMIT");
    let tinycc =
        fs::read_to_string(&tinycc_file).map_err(|err| io_failure("read", &tinycc_file, &err))?;
    Ok(format!(
        "x2 {version} is licensed under {licence} (SPDX expression).\n\
         \n\
         This installation also contains CPython {pin} code under the Python Software Foundation\n\
         License Version 2, whose text is lib/python3.15/LICENSE.txt:\n\
         \n\
         - lib/python3.15: CPython's standard library;\n\
         - include/python3.15: CPython's C API headers, as patched for x2;\n\
         - lib/x2/lib-dynload: CPython's C standard-library modules, built for x2.\n\
         \n\
         bin/x2 links TinyCC, oven-sh/tinycc at commit {tinycc}, unmodified, under the\n\
         GNU Lesser General Public License version 2.1 or later, whose text is\n\
         LICENSE-TinyCC.txt. Its source is https://github.com/oven-sh/tinycc/tree/{tinycc}.\n",
        version = env!("CARGO_PKG_VERSION"),
        licence = env!("CARGO_PKG_LICENSE"),
        pin = pin.trim(),
        tinycc = tinycc.trim(),
    ))
}

/// Copies the tree `from` to `to`, keeping the entries whose path below `from` `keep`
/// accepts (a directory that is not kept is skipped whole); symbolic links are copied as
/// links.
fn copy_tree(from: &Path, to: &Path, keep: &dyn Fn(&Path) -> bool) -> Result<(), Failure> {
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let directory = from.join(&relative);
        create_dir(&to.join(&relative))?;
        let entries =
            fs::read_dir(&directory).map_err(|err| io_failure("read", &directory, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| io_failure("read", &directory, &err))?;
            let child = relative.join(entry.file_name());
            if !keep(&child) {
                continue;
            }
            let source = entry.path();
            let target = to.join(&child);
            let kind = entry
                .file_type()
                .map_err(|err| io_failure("read", &source, &err))?;
            if kind.is_dir() {
                pending.push(child);
            } else if kind.is_symlink() {
                let link =
                    fs::read_link(&source).map_err(|err| io_failure("read", &source, &err))?;
                std::os::unix::fs::symlink(&link, &target)
                    .map_err(|err| io_failure("link", &target, &err))?;
            } else {
                copy_file(&source, &target)?;
            }
        }
    }
    Ok(())
}

/// Removes `directory` when it exists and is empty.
fn remove_if_empty(directory: &Path) -> Result<(), Failure> {
    let empty = fs::read_dir(directory).is_ok_and(|mut entries| entries.next().is_none());
    if empty {
        fs::remove_dir(directory).map_err(|err| io_failure("remove", directory, &err))?;
    }
    Ok(())
}

fn create_dir(directory: &Path) -> Result<(), Failure> {
    fs::create_dir_all(directory).map_err(|err| io_failure("create", directory, &err))
}

fn copy_file(from: &Path, to: &Path) -> Result<(), Failure> {
    fs::copy(from, to)
        .map(drop)
        .map_err(|err| io_failure("copy", from, &err))
}

fn write(path: &Path, text: &str) -> Result<(), Failure> {
    fs::write(path, text).map_err(|err| io_failure("write", path, &err))
}

fn io_failure(action: &str, path: &Path, err: &io::Error) -> Failure {
    Failure::new(format!("cannot {action} {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::keep_stdlib_entry;
    use std::path::Path;

    #[test]
    fn the_copy_drops_caches_packages_and_cpython_build_artifacts() {
        for kept in [
            "os.py",
            "importlib/_bootstrap.py",
            "ensurepip/_bundled/pip-26.2.2-py3-none-any.whl",
            "site-packages",
            "site-packages/README.txt",
            "lib-dynload",
            "LICENSE.txt",
            "json/tool.py",
        ] {
            assert!(keep_stdlib_entry(Path::new(kept)), "{kept}");
        }
        for dropped in [
            "__pycache__",
            "json/__pycache__/tool.cpython-315.pyc",
            "site-packages/pip",
            "lib-dynload/_dbm.cpython-315-darwin.so",
            "config-3.15-darwin",
            "_sysconfigdata__darwin_darwin.py",
            "_sysconfig_vars__darwin_darwin.json",
            "build-details.json",
            "EXTERNALLY-MANAGED",
        ] {
            assert!(!keep_stdlib_entry(Path::new(dropped)), "{dropped}");
        }
    }
}
