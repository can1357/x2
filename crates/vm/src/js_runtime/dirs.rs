//! Filesystem probes shared by the candidates of one module resolution. Exact paths go
//! straight to `stat`; only a search for siblings (extensions, rewrites, index files)
//! lists a directory. A listing rules out absent names, not permissions or file types:
//! the OS still decides whether a possible match is a file or directory, follows links,
//! and handles case and normalization. Nothing here survives the request.

use std::fs;
use std::io::ErrorKind;

use frontend::hash::{FastMap, FastSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Other,
}

/// The filesystem answers used by one resolution. Empty maps don't allocate.
#[derive(Default)]
pub(super) struct Probes {
    /// Case-folded ASCII names (`None`: stat instead). Unicode folding can even map
    /// non-ASCII entries to ASCII lookups, so don't reject names from a mixed listing.
    listings: FastMap<Box<str>, Option<FastSet<Box<str>>>>,
    stats: FastMap<Box<str>, Kind>,
    /// Missing, unreadable and malformed manifests must not cause extra opens when a
    /// tsconfig candidate and ordinary package resolution visit the same directory.
    manifests: FastMap<Box<str>, Option<Vec<u8>>>,
}

impl Probes {
    pub(super) fn manifest(&mut self, dir: &str) -> Option<&[u8]> {
        if !self.manifests.contains_key(dir) {
            let contents = fs::read(std::path::Path::new(dir).join("package.json")).ok();
            self.manifests.insert(dir.into(), contents);
        }
        self.manifests.get(dir)?.as_deref()
    }

    /// Try each extension of `base + stem`. The second piece is `/index` for directory
    /// probes; accepting it separately lets the whole family use one filename buffer.
    pub(super) fn extensions(&mut self, base: &str, stem: &str, extensions: &[&str]) -> Option<String> {
        if extensions.is_empty() {
            return None;
        }
        let mut candidate = String::with_capacity(base.len() + stem.len() + 5);
        candidate.push_str(base);
        candidate.push_str(stem);
        if extensions.len() > 1 && let Some((dir, _)) = split(&candidate) {
            self.list(dir);
        }
        let len = candidate.len();
        for extension in extensions {
            candidate.truncate(len);
            candidate.push_str(extension);
            if self.is_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn list(&mut self, dir: &str) {
        if !self.listings.contains_key(dir) {
            self.listings.insert(dir.into(), names(dir));
        }
    }

    pub(super) fn is_file(&mut self, path: &str) -> bool {
        self.kind(path) == Kind::File
    }

    pub(super) fn is_dir(&mut self, path: &str) -> bool {
        self.kind(path) == Kind::Dir
    }

    fn kind(&mut self, path: &str) -> Kind {
        if let Some(&kind) = self.stats.get(path) {
            return kind;
        }
        if let Some((dir, name)) = split(path)
            && let Some(Some(names)) = self.listings.get(dir)
            && name.is_ascii()
        {
            let folded;
            let key = if name.bytes().any(|ch| ch.is_ascii_uppercase()) {
                folded = name.to_ascii_lowercase();
                folded.as_str()
            } else {
                name
            };
            if !names.contains(key) {
                return Kind::Other;
            }
        }
        let kind = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => Kind::File,
            Ok(meta) if meta.is_dir() => Kind::Dir,
            _ => Kind::Other,
        };
        // An exact file ends the simple-import path: don't allocate a map or copy its name.
        if kind != Kind::File || !self.stats.is_empty() || !self.listings.is_empty() {
            self.stats.insert(path.into(), kind);
        }
        kind
    }
}

fn names(dir: &str) -> Option<FastSet<Box<str>>> {
    let reader = match fs::read_dir(dir) {
        Ok(reader) => reader,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Some(FastSet::default()),
        Err(_) => return None,
    };
    let mut names = FastSet::default();
    // Each fallback checks only a handful of extensions. Do not copy a whole workspace
    // or node_modules into a temporary hash table for every extensionless import.
    const MAX_NAMES: usize = 64;
    for (index, entry) in reader.enumerate() {
        if index == MAX_NAMES {
            return None;
        }
        let mut name = entry.ok()?.file_name().into_string().ok()?;
        if !name.is_ascii() {
            return None;
        }
        name.make_ascii_lowercase();
        names.insert(name.into_boxed_str());
    }
    Some(names)
}

/// `path` with symbolic links resolved, or itself when that fails.
pub(crate) fn canonical(path: &str) -> String {
    fs::canonicalize(path).map_or_else(|_| path.to_owned(), |real| real.to_string_lossy().into_owned())
}

fn split(path: &str) -> Option<(&str, &str)> {
    let (dir, name) = path.rsplit_once('/')?;
    if !path.starts_with('/') || matches!(name, "" | "." | "..") {
        return None;
    }
    Some((if dir.is_empty() { "/" } else { dir }, name))
}
