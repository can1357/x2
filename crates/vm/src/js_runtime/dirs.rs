//! Module-resolution probes. Exact hits use the kernel directly. For an extension family,
//! skip absent siblings using a process-wide, stamp-validated directory listing.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use frontend::hash::{FastMap, FastSet};

/// Conservative membership filter for extension probes. A hit still goes through the OS:
/// symlink targets need not be in this directory, and spelling, search permission and
/// file type belong to the kernel. Keep fresh/ambiguous directories on the direct path.
struct Listing {
    stamp: [i64; 6],
    names: Option<FastSet<u64>>,
}

fn directory_stamp(dir: &str) -> Option<[i64; 6]> {
    let m = fs::metadata(dir).ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    // A coarse filesystem can still timestamp a second mutation in its current tick.
    (m.is_dir() && m.ctime() >= 0 && (m.ctime() as u64) < now).then_some([
        m.dev() as i64, m.ino() as i64, m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(),
    ])
}

// Fold ASCII only. A collision gives an extra kernel lookup, never a wrong match.
fn folded(mut hash: u64, bytes: &[u8]) -> u64 {
    for b in bytes { hash = (hash ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x100000001b3); }
    hash
}

// A user-space/network filesystem may resolve aliases it never returns in readdir
// (e.g. DOS short names). Do not use a negative listing on such a filesystem.
fn enumerable(dir: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Ok(path) = std::ffi::CString::new(dir) else { return false };
        let mut out = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path is terminated and a successful statfs initializes `out`.
        let stat = unsafe {
            if libc::statfs(path.as_ptr(), out.as_mut_ptr()) != 0 { return false; }
            out.assume_init()
        };
        #[cfg(target_os = "macos")]
        {
            let name = stat.f_fstypename.map(|c| c as u8);
            return name.starts_with(b"apfs\0") || name.starts_with(b"hfs\0");
        }
        #[cfg(target_os = "linux")]
        return matches!(stat.f_type as libc::c_long, libc::EXT4_SUPER_MAGIC | libc::XFS_SUPER_MAGIC
            | libc::BTRFS_SUPER_MAGIC | libc::TMPFS_MAGIC);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    false
}

impl Listing {
    const SEED: u64 = 0xcbf29ce484222325;

    fn names(dir: &str) -> Option<FastSet<u64>> {
        let mut names = FastSet::default();
        for (i, entry) in fs::read_dir(dir).ok()?.enumerate() {
            let name = entry.ok()?.file_name();
            let bytes = name.as_encoded_bytes();
            // Non-ASCII normalization and case folding are filesystem-specific.
            if i >= 4096 || !bytes.is_ascii() { return None; }
            names.insert(folded(Self::SEED, bytes));
        }
        Some(names)
    }

    fn get(dir: &str) -> Option<Arc<Self>> {
        static DIRECTORIES: LazyLock<Mutex<FastMap<Box<str>, Arc<Listing>>>> =
            LazyLock::new(|| Mutex::new(FastMap::default()));
        let stamp = directory_stamp(dir)?;
        let lock = || DIRECTORIES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = lock().get(dir).filter(|cached| cached.stamp == stamp) {
            return Some(Arc::clone(found));
        }
        let names = enumerable(dir).then(|| Self::names(dir)).flatten();
        if directory_stamp(dir)? != stamp { return None; }
        let listing = Arc::new(Self { stamp, names });
        let mut dirs = lock();
        if dirs.len() >= 512 { dirs.clear(); }
        dirs.insert(dir.into(), Arc::clone(&listing));
        Some(listing)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Other,
}

/// The filesystem answers used by one resolution. Empty maps don't allocate.
#[derive(Default)]
pub(super) struct Probes {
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
        let len = candidate.len();
        let split = candidate.rfind('/');
        let listing = split.and_then(|slash| Listing::get(&candidate[..slash.max(1)]));
        let filter = split.zip(listing.as_deref()).and_then(|(slash, listing)| {
            let base = &candidate.as_bytes()[slash + 1..];
            base.is_ascii().then(|| (listing.names.as_ref(), folded(Listing::SEED, base)))
        });
        for extension in extensions {
            if let Some((Some(names), hash)) = filter
                && !names.contains(&folded(hash, extension.as_bytes())) { continue; }
            candidate.truncate(len);
            candidate.push_str(extension);
            if let Some(found) = self.file(&candidate) {
                return Some(found);
            }
        }
        None
    }

    /// A candidate's canonical filename. On Darwin the same lookup reports its type
    /// and, for an already canonical path, confirms its spelling.
    pub(super) fn file(&mut self, path: &str) -> Option<String> {
        if let Some(&kind) = self.stats.get(path) {
            return (kind == Kind::File).then(|| canonical(path));
        }
        #[cfg(target_os = "macos")]
        if let Some((kind, same)) = type_and_spelling(path.as_bytes()) {
            self.remember(path, kind);
            return (kind == Kind::File).then(|| if same { path.to_owned() } else { realpath(path) });
        }
        (self.kind(path) == Kind::File).then(|| realpath(path))
    }

    pub(super) fn is_dir(&mut self, path: &str) -> bool {
        self.kind(path) == Kind::Dir
    }

    fn kind(&mut self, path: &str) -> Kind {
        if let Some(&kind) = self.stats.get(path) {
            return kind;
        }
        let kind = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => Kind::File,
            Ok(meta) if meta.is_dir() => Kind::Dir,
            _ => Kind::Other,
        };
        self.remember(path, kind);
        kind
    }

    fn remember(&mut self, path: &str, kind: Kind) {
        // An exact file ends the simple-import path: don't allocate a map or copy its name.
        if kind != Kind::File || !self.stats.is_empty() {
            self.stats.insert(path.into(), kind);
        }
    }
}

/// `path` with symbolic links resolved, or itself when that fails.
pub(crate) fn canonical(path: &str) -> String {
    #[cfg(target_os = "macos")]
    if matches!(type_and_spelling(path.as_bytes()), Some((_, true))) {
        return path.to_owned();
    }
    realpath(path)
}

fn realpath(path: &str) -> String {
    fs::canonicalize(path).map_or_else(|_| path.to_owned(), |real| real.to_string_lossy().into_owned())
}

/// Darwin's `realpath` walks every path component even for the ordinary absolute paths
/// most imports resolve to. The kernel can confirm one of those in one lookup. Never
/// substitute a *different* kernel path: e.g. firmlink aliases can differ from realpath.
#[cfg(target_os = "macos")]
fn type_and_spelling(path: &[u8]) -> Option<(Kind, bool)> {
    const MAX: usize = libc::PATH_MAX as usize;
    if path.first() != Some(&b'/') || path.len() >= MAX || path.contains(&0) {
        return None;
    }
    let mut name = [0_u8; MAX];
    name[..path.len()].copy_from_slice(path);
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_OBJTYPE | libc::ATTR_CMN_FULLPATH,
        volattr: 0, dirattr: 0, fileattr: 0, forkattr: 0,
    };
    // The result is a length, vnode type, attrreference (relative offset, NUL-inclusive length),
    // then the path. Decline any other layout, including truncated results.
    #[repr(C)]
    struct ResultPath {
        size: u32,
        vnode_type: u32,
        reference: libc::attrreference_t,
        text: [u8; MAX],
    }
    let mut output = core::mem::MaybeUninit::<ResultPath>::uninit();
    // SAFETY: `name` is terminated, `attrs` requests a vnode type and a variable-length field,
    // and the aligned output has room for the header and a maximum-length path.
    unsafe {
        let buf = output.as_mut_ptr();
        if libc::getattrlist(name.as_ptr().cast(), (&raw mut attrs).cast(), buf.cast(), size_of::<ResultPath>(), 0) != 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOENT | libc::ENOTDIR) => Some((Kind::Other, false)),
                _ => None, // An unsupported attribute is not a negative stat.
            };
        }
        let bytes = (*buf).size as usize;
        let start = core::mem::offset_of!(ResultPath, text);
        if bytes < start || bytes > size_of::<ResultPath>() { return None; }
        // `enum vtype` from sys/vnode.h: VNON = 0, VREG = 1, VDIR = 2.
        let kind = match (*buf).vnode_type {
            0 => return None,
            1 => Kind::File,
            2 => Kind::Dir,
            _ => Kind::Other,
        };
        let same = bytes > start + path.len()
            && (*buf).reference.attr_dataoffset as usize == size_of::<libc::attrreference_t>()
            && (*buf).reference.attr_length as usize == path.len() + 1
            && core::slice::from_raw_parts((&raw const (*buf).text).cast::<u8>(), path.len() + 1) == &name[..=path.len()];
        Some((kind, same))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_filter_never_rejects_ascii_case_aliases_or_dangling_links() {
        let dir = std::env::temp_dir().join(format!("x2-probe-listing-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Entry.TS"), []).unwrap();
        std::os::unix::fs::symlink("not-created", dir.join("pick.tsx")).unwrap();
        let names = Listing::names(dir.to_str().unwrap()).unwrap();
        assert!(names.contains(&folded(folded(Listing::SEED, b"entry"), b".ts")));
        assert!(names.contains(&folded(Listing::SEED, b"pick.tsx")));
        fs::write(dir.join("café.ts"), []).unwrap();
        assert!(Listing::names(dir.to_str().unwrap()).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
