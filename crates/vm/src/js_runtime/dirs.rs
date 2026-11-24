//! Directory listings for module resolution, read once per process as Bun's resolver keeps
//! its `DirInfo`.
//!
//! [`super::resolve`] and [`super::tsconfig`] probe many candidate paths per import: each
//! extension, `index`, `package.json`, `tsconfig.json`, every `node_modules` folder up the
//! tree. One `readdir` of a directory answers all of its probes, where a `stat` per probe
//! made resolution most of a large program's start-up (more on network file systems, where
//! a missing name costs a round trip). Canonical paths likewise resolve each directory once
//! instead of every component of every file.
//!
//! A listing answers for the names it holds exactly. A symbolic link is followed with a
//! `stat`, remembered. A name the listing lacks is still checked with a `stat` when it
//! matches an entry but for ASCII case, or is not ASCII: a case- or normalization-insensitive
//! file system (APFS, HFS+) finds it under another spelling. A directory that exists but
//! cannot be listed falls back to a `stat` per probe.
//!
//! Listings are not revalidated: a file created after its directory was listed is found
//! once [`forget`] drops them, which resolution does before it retries a specifier that did
//! not resolve.

use std::fs;
use std::io::ErrorKind;
use std::sync::{Mutex, MutexGuard, PoisonError};

use frontend::hash::{FastMap, FastSet};

/// What a path names, symbolic links followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    /// A device, socket or FIFO.
    Other,
    Missing,
}

impl Kind {
    fn of(file_type: fs::FileType) -> Self {
        if file_type.is_file() {
            Self::File
        } else if file_type.is_dir() {
            Self::Dir
        } else {
            Self::Other
        }
    }
}

/// A listed name.
#[derive(Clone, Copy)]
enum Entry {
    /// Not a symbolic link.
    Plain(Kind),
    /// A symbolic link, with what it leads to once followed.
    Link(Option<Kind>),
}

/// One directory's entries.
enum Listing {
    /// Each entry by name, and the ASCII-lowercased names.
    Read { entries: FastMap<Box<str>, Entry>, folded: FastSet<Box<str>> },
    /// No such directory.
    Absent,
    /// A directory that could not be listed: every probe `stat`s.
    Unlisted,
}

/// The listings and canonical directories seen so far.
#[derive(Default)]
struct State {
    listings: FastMap<Box<str>, Listing>,
    /// Each directory's canonical path (symbolic links resolved), by its path as given.
    canonical: FastMap<Box<str>, Option<Box<str>>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `path` names a regular file (through symbolic links).
pub(crate) fn is_file(path: &str) -> bool {
    kind(path) == Kind::File
}

/// Whether `path` names a directory (through symbolic links).
pub(crate) fn is_dir(path: &str) -> bool {
    kind(path) == Kind::Dir
}

/// `path` with its symbolic links resolved, itself when that fails.
///
/// A file or directory its directory's listing holds (not a symbolic link) is the
/// directory's canonical path (resolved once) and its name; anything else resolves in full.
pub(crate) fn canonical(path: &str) -> String {
    let full = || fs::canonicalize(path).map_or_else(|_| path.to_owned(), |real| real.to_string_lossy().into_owned());
    let Some((dir, name)) = split(path) else { return full() };
    if !matches!(listed(dir, name), Some(Entry::Plain(Kind::File | Kind::Dir))) {
        return full();
    }
    if dir.is_empty() {
        return path.to_owned();
    }
    let mut guard = lock();
    let state = guard.get_or_insert_with(State::default);
    let resolved = state.canonical.entry(dir.into()).or_insert_with(|| {
        fs::canonicalize(dir).ok().map(|real| real.to_string_lossy().into())
    });
    match resolved.as_deref() {
        Some("/") => format!("/{name}"),
        Some(real) => format!("{real}/{name}"),
        None => full(),
    }
}

/// Drops every listing and canonical directory; `false` when there were none.
pub(crate) fn forget() -> bool {
    lock().take().is_some_and(|state| !state.listings.is_empty() || !state.canonical.is_empty())
}

/// What `path` names: from its directory's listing when it can answer, else a `stat`.
fn kind(path: &str) -> Kind {
    match split(path).and_then(|(dir, name)| listed(dir, name)) {
        Some(Entry::Plain(kind) | Entry::Link(Some(kind))) => kind,
        Some(Entry::Link(None)) | None => stat(path),
    }
}

/// What `name` is in the listing of `dir`, read on first use, a symbolic link followed;
/// `None` when the listing cannot tell (see the module documentation).
fn listed(dir: &str, name: &str) -> Option<Entry> {
    let mut guard = lock();
    let state = guard.get_or_insert_with(State::default);
    let listing = state.listings.entry(dir.into()).or_insert_with(|| list(dir));
    match listing {
        Listing::Absent => Some(Entry::Plain(Kind::Missing)),
        Listing::Unlisted => None,
        Listing::Read { entries, folded } => match entries.get_mut(name) {
            Some(Entry::Link(target @ None)) => Some(Entry::Link(Some(*target.insert(stat(&format!("{dir}/{name}")))))),
            Some(entry) => Some(*entry),
            None if name.is_ascii() && !folded.contains(name.to_ascii_lowercase().as_str()) => {
                Some(Entry::Plain(Kind::Missing))
            }
            None => None,
        },
    }
}

fn list(dir: &str) -> Listing {
    let reader = match fs::read_dir(if dir.is_empty() { "/" } else { dir }) {
        Ok(reader) => reader,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Listing::Absent,
        Err(_) => return Listing::Unlisted,
    };
    let mut entries = FastMap::default();
    let mut folded = FastSet::default();
    for entry in reader {
        let Ok(entry) = entry else { return Listing::Unlisted };
        let Ok(file_type) = entry.file_type() else { return Listing::Unlisted };
        // A name that is not UTF-8 never matches a probe.
        let Ok(name) = entry.file_name().into_string() else { continue };
        folded.insert(name.to_ascii_lowercase().into_boxed_str());
        let entry = if file_type.is_symlink() { Entry::Link(None) } else { Entry::Plain(Kind::of(file_type)) };
        entries.insert(name.into_boxed_str(), entry);
    }
    Listing::Read { entries, folded }
}

fn stat(path: &str) -> Kind {
    fs::metadata(path).map_or(Kind::Missing, |meta| Kind::of(meta.file_type()))
}

/// An absolute path's directory (`""` for the root) and final name; `None` for a relative
/// path or a last segment that is empty, `.` or `..`.
fn split(path: &str) -> Option<(&str, &str)> {
    let (dir, name) = path.rsplit_once('/')?;
    if !path.starts_with('/') || matches!(name, "" | "." | "..") {
        return None;
    }
    Some((dir, name))
}
