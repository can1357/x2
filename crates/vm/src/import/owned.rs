//! x2's own standard-library modules (ADR 0165): Python sources compiled into the binary
//! that stand in for the pinned standard library's, or that the standard library lacks
//! (`_x2_tags`, ADR 0175; `_x2_venv`, ADR 0177).
//!
//! The importer loads modules from files (source loader, code cache, `__file__`, `linecache`,
//! `runpy`), so the sources are written once per user to
//! `<user cache>/x2/lib/<digest of the sources>` and the standard library's file finder looks
//! there for the modules x2 owns ([`overlay`]), and the finder of one of its package
//! directories for a submodule x2 owns. Each file is written under a temporary name
//! and renamed into place, and the first import of a process writes the files that are missing
//! (all of them the first time, later what a cache cleaner removed); a binary with other
//! sources uses another directory. Without a writable user cache, or with `X2_OWN_LIB=0`, the
//! pinned standard library's module is imported instead (same behaviour, slower), and a module
//! the standard library lacks is not there.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

/// One embedded source file: its path below the library directory and its text.
struct Source {
    path: &'static str,
    text: &'static str,
}

/// The [`Source`]s at the given paths below the repository's `lib/`.
macro_rules! sources {
    ($($path:literal),* $(,)?) => {
        &[$(Source { path: $path, text: include_str!(concat!("../../../../lib/", $path)) }),*]
    };
}

/// Every file of x2's library.
const SOURCES: &[Source] = sources![
    "multiprocessing/connection.py",
    "multiprocessing/reduction.py",
    "json/__init__.py",
    "json/__main__.py",
    "json/decoder.py",
    "json/encoder.py",
    "json/scanner.py",
    "json/tool.py",
    "_x2_tags.py",
    "http/server.py",
    "urllib/request.py",
    "_x2_venv.py",
    "linecache.py",
    "multiprocessing/context.py",
    "email/parser.py",
    "http/client.py",
    "re/__init__.py",
];

/// The modules [`SOURCES`] provides in place of the standard library's, or beside them when
/// the standard library has none of that name: a package with all its submodules
/// (`<name>/…`), a top-level module (`<name>.py`), or one submodule of a package the standard
/// library keeps (`<package>/<name>.py` for `package.name`).
const MODULES: &[&str] = &[
    "multiprocessing.connection",
    "multiprocessing.reduction",
    "json",
    "_x2_tags",
    "http.server",
    "urllib.request",
    "_x2_venv",
    "linecache",
    "multiprocessing.context",
    "email.parser",
    "http.client",
    "re",
];

/// FNV-1a over every path and text of [`SOURCES`], each followed by a zero byte.
const DIGEST: u64 = {
    const fn absorb(mut hash: u64, bytes: &[u8]) -> u64 {
        let mut index = 0;
        while index < bytes.len() {
            hash = (hash ^ bytes[index] as u64).wrapping_mul(0x0000_0100_0000_01b3);
            index += 1;
        }
        hash.wrapping_mul(0x0000_0100_0000_01b3)
    }
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut index = 0;
    while index < SOURCES.len() {
        hash = absorb(hash, SOURCES[index].path.as_bytes());
        hash = absorb(hash, SOURCES[index].text.as_bytes());
        index += 1;
    }
    hash
};

/// How long another build's library directory may go unmodified before it is removed.
const STALE: Duration = Duration::from_hours(30 * 24);

/// The directory holding [`SOURCES`], if this user has or could be given one.
static DIRECTORY: LazyLock<Option<PathBuf>> = LazyLock::new(materialise);

/// The path of `name`'s parent package below a library directory, and `name`'s last part.
fn split(name: &str) -> (PathBuf, &str) {
    let (parent, leaf) = name.rsplit_once('.').unwrap_or(("", name));
    (
        parent.split('.').filter(|part| !part.is_empty()).collect(),
        leaf,
    )
}

/// The directory the file finder of `base` searches for the module `name` instead of `base`:
/// the directory of x2's library that corresponds to `base`, when x2 ships `name` and `base`
/// is where the standard library keeps (or would keep) it.
pub(super) fn overlay(base: &Path, name: &str) -> Option<PathBuf> {
    if !MODULES.contains(&name) {
        return None;
    }
    let (parent, _) = split(name);
    if base != super::default_stdlib_path().join(&parent) {
        return None;
    }
    Some(DIRECTORY.as_deref()?.join(parent))
}

/// Is `path` the file x2's library holds for the module `name` (not a package)?
///
/// The importer names the code of a module `CPython` freezes `<frozen NAME>` when it loads the
/// standard library's file; x2's file for such a module is named the same way.
pub(super) fn is_module_file(name: &str, path: &Path) -> bool {
    MODULES.contains(&name) && {
        let (parent, leaf) = split(name);
        DIRECTORY
            .as_deref()
            .is_some_and(|directory| path == directory.join(parent).join(format!("{leaf}.py")))
    }
}

/// Can x2's own modules be imported: is the library directory there?
pub(super) fn available() -> bool {
    DIRECTORY.is_some()
}

/// The directory holding [`SOURCES`], after writing whichever of them it lacks.
fn materialise() -> Option<PathBuf> {
    if std::env::var_os("X2_OWN_LIB").is_some_and(|value| value == "0") {
        return None;
    }
    let code = crate::source::user_cache_root()?;
    let root = code.parent()?.join("lib");
    let directory = root.join(format!("{DIGEST:016x}"));
    let created = !directory.is_dir();
    ensure(&directory).ok()?;
    if created {
        prune(&root, &directory);
    }
    Some(directory)
}

/// Writes every source that is not a file below `directory`: all of them the first time, and
/// later the ones a cache cleaner removed.
///
/// Each file is written under a temporary name and renamed into place, so a file that exists
/// is complete and concurrent writers race harmlessly.
fn ensure(directory: &Path) -> io::Result<()> {
    for source in SOURCES {
        let file = directory.join(source.path);
        if file.is_file() {
            continue;
        }
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
        let installed =
            fs::write(&temporary, source.text).and_then(|()| fs::rename(&temporary, &file));
        if installed.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        installed?;
    }
    Ok(())
}

/// Removes the entries of `root` other than `current` that nothing modified for [`STALE`]:
/// the libraries of builds no longer run.
fn prune(root: &Path, current: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = path != current
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE);
        if stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{DIGEST, DIRECTORY, MODULES, SOURCES, ensure, overlay, split};

    /// A directory of this process's own for the test `name`.
    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "x2-owned-{name}-{DIGEST:016x}-{}",
            std::process::id()
        ))
    }

    /// Every file below `directory`, relative to it, sorted.
    fn files(directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![directory.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(&current).expect("list").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(directory).expect("below the directory");
                    found.push(relative.to_string_lossy().into_owned());
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn every_source_belongs_to_a_listed_module_and_every_module_has_a_source() {
        for source in SOURCES {
            // `json/decoder.py` is `json.decoder`, found through the package `json`.
            let stem = source.path.strip_suffix(".py").expect("a Python file");
            let name = stem
                .strip_suffix("/__init__")
                .unwrap_or(stem)
                .replace('/', ".");
            let listed = MODULES.iter().any(|module| {
                name == *module
                    || name
                        .strip_prefix(module)
                        .is_some_and(|rest| rest.starts_with('.'))
            });
            assert!(listed, "{}", source.path);
            assert!(!source.text.is_empty(), "{}", source.path);
        }
        for module in MODULES {
            let (parent, leaf) = split(module);
            let file = parent.join(format!("{leaf}.py"));
            let package = parent.join(leaf).join("__init__.py");
            let found = SOURCES
                .iter()
                .any(|source| Path::new(source.path) == file || Path::new(source.path) == package);
            assert!(found, "{module}");
        }
    }

    #[test]
    fn a_module_the_standard_library_lacks_is_served_from_its_root_only() {
        let stdlib = super::super::default_stdlib_path();
        assert!(!stdlib.join("_x2_tags.py").exists());
        assert_eq!(
            overlay(stdlib, "_x2_tags"),
            DIRECTORY.as_deref().map(Path::to_path_buf)
        );
        assert_eq!(overlay(&stdlib.join("json"), "_x2_tags"), None);
        assert_eq!(overlay(Path::new("/elsewhere"), "_x2_tags"), None);
        assert_eq!(overlay(stdlib, "_x2_tags_other"), None);
    }

    #[test]
    fn module_names_split_into_the_package_path_and_the_leaf() {
        assert_eq!(split("json"), (PathBuf::new(), "json"));
        assert_eq!(
            split("multiprocessing.context"),
            (PathBuf::from("multiprocessing"), "context")
        );
        assert_eq!(split("a.b.c"), (PathBuf::from("a/b"), "c"));
    }

    #[test]
    fn written_directory_holds_exactly_the_embedded_text() {
        let directory = scratch("fresh");
        ensure(&directory).expect("write the library");
        for source in SOURCES {
            let text = fs::read_to_string(directory.join(source.path)).expect("read back");
            assert_eq!(text, source.text, "{}", source.path);
        }
        let mut expected: Vec<_> = SOURCES
            .iter()
            .map(|source| source.path.to_owned())
            .collect();
        expected.sort();
        assert_eq!(files(&directory), expected);
        fs::remove_dir_all(&directory).expect("remove the library");
    }

    #[test]
    fn missing_files_are_written_again_and_present_ones_left_alone() {
        let directory = scratch("repair");
        ensure(&directory).expect("write the library");
        let (removed, kept) = (&SOURCES[2], &SOURCES[0]);
        fs::remove_file(directory.join(removed.path)).expect("remove one file");
        fs::write(directory.join(kept.path), "# edited\n").expect("edit another");
        ensure(&directory).expect("repair the library");
        let read = |path: &str| fs::read_to_string(directory.join(path)).expect("read back");
        assert_eq!(read(removed.path), removed.text);
        assert_eq!(read(kept.path), "# edited\n");
        assert_eq!(files(&directory).len(), SOURCES.len());
        // A package directory removed whole comes back too, and so does a module's file.
        fs::remove_dir_all(directory.join(split(MODULES[0]).0)).expect("remove the package");
        fs::remove_file(directory.join("linecache.py")).expect("remove the module");
        ensure(&directory).expect("rewrite the library");
        assert_eq!(read(kept.path), kept.text);
        assert!(read("linecache.py").contains("_open_source"));
        assert_eq!(files(&directory).len(), SOURCES.len());
        fs::remove_dir_all(&directory).expect("remove the library");
    }
}
