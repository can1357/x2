//! Bun-style process-wide module-resolution directory snapshots. A failed resolution gets
//! one new pass that replaces each snapshot it uses. Hits never poll directory timestamps.

use std::fs;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use fast_hash::{FastMap, FastSet};
use super::resolve::Package;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { File, Dir, Other, Probe }

/// Exact names have the type returned by readdir. A folded spelling is only a hint to
/// consult the OS: case-sensitive volumes can contain both `a.ts` and `A.ts`. Likewise
/// only the kernel knows Unicode normalization rules, symlink targets and unlisted aliases.
struct Listing {
    names: FastMap<Box<[u8]>, Kind>,
    trust_absence: bool,
}

impl Listing {
    fn read(dir: &str) -> Option<Self> {
        // A directory can allow listing but deny traversal. Opening '/.' requires search
        // permission on dir itself, just as looking up a child does.
        let entries = match fs::read_dir(format!("{dir}/.")) {
            Ok(entries) => entries,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                return Some(Self { names: FastMap::default(), trust_absence: true });
            }
            Err(_) => return None,
        };
        let mut names = FastMap::default();
        let mut trust_absence = enumerable(dir);
        for entry in entries {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if !name.is_ascii() { trust_absence = false; }
            if name.iter().any(u8::is_ascii_uppercase) {
                names.entry(name.to_ascii_lowercase().into_boxed_slice()).or_insert(Kind::Probe);
            }
            let kind = match entry.file_type() {
                Ok(t) if t.is_file() => Kind::File,
                Ok(t) if t.is_dir() => Kind::Dir,
                Ok(t) if !t.is_symlink() => Kind::Other,
                _ => Kind::Probe,
            };
            names.insert(name.into(), kind);
        }
        Some(Self { names, trust_absence })
    }

    fn entry(&self, name: &str) -> Kind {
        let bytes = name.as_bytes();
        if let Some(&kind) = self.names.get(bytes) { return kind; }
        if !self.trust_absence || !bytes.is_ascii() ||
            (bytes.iter().any(u8::is_ascii_uppercase) && self.names.contains_key(bytes.to_ascii_lowercase().as_slice())) {
            Kind::Probe
        } else { Kind::Other }
    }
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

pub(super) struct Directory {
    entries: OnceLock<Option<Listing>>,
    canonical: OnceLock<Option<Box<str>>>,
    manifest: OnceLock<Option<Box<[u8]>>>,
    pub(super) package: OnceLock<Option<Arc<Package>>>,
}

impl Directory {
    fn new() -> Self {
        Self { entries: OnceLock::new(), canonical: OnceLock::new(), manifest: OnceLock::new(), package: OnceLock::new() }
    }

    fn entry(&self, dir: &str, name: &str) -> Kind {
        self.entries.get_or_init(|| Listing::read(dir)).as_ref().map_or(Kind::Probe, |list| list.entry(name))
    }

    fn canonical(&self, dir: &str) -> Option<&str> {
        self.canonical.get_or_init(|| canonical_existing(dir).map(String::into_boxed_str)).as_deref()
    }

    pub(super) fn manifest(&self, dir: &str) -> Option<&[u8]> {
        self.manifest.get_or_init(|| {
            if matches!(self.entry(dir, "package.json"), Kind::Other | Kind::Dir) { return None; }
            fs::read(std::path::Path::new(dir).join("package.json")).ok().map(Vec::into_boxed_slice)
        }).as_deref()
    }

    fn file(&self, path: &str, dir: &str, name: &str) -> Option<String> {
        match self.entry(dir, name) {
            Kind::File => {
                let parent = self.canonical(dir)?;
                Some(if parent == dir { path.to_owned() } else { format!("{}/{name}", parent.trim_end_matches('/')) })
            }
            Kind::Probe => direct_file(path),
            _ => None,
        }
    }
}

static DIRECTORIES: LazyLock<Mutex<FastMap<Box<str>, Arc<Directory>>>> =
    LazyLock::new(|| Mutex::new(FastMap::default()));

#[derive(Default)]
pub(super) struct Probes {
    /// During the retry only, replace stale directories on first visit. A normal hit
    /// allocates no tracking set, and a miss doesn't flush unrelated directories.
    refreshed: Option<FastSet<Box<str>>>,
}

impl Probes {
    pub(super) fn retry() -> Self { Self { refreshed: Some(FastSet::default()) } }

    pub(super) fn refreshing(&self) -> bool { self.refreshed.is_some() }

    pub(super) fn directory(&mut self, dir: &str) -> Arc<Directory> {
        // Relative NODE_PATH entries depend on the current working directory.
        if !dir.starts_with('/') { return Arc::new(Directory::new()); }
        let refresh = self.refreshed.as_mut().is_some_and(|dirs| !dirs.contains(dir) && dirs.insert(dir.into()));
        let mut dirs = DIRECTORIES.lock().unwrap_or_else(|e| e.into_inner());
        if !refresh && let Some(cached) = dirs.get(dir) { return cached.clone(); }
        let directory = Arc::new(Directory::new());
        dirs.insert(dir.into(), directory.clone());
        directory
    }

    pub(super) fn canonical_dir(&mut self, dir: &str) -> Option<String> {
        self.directory(dir).canonical(dir).map(str::to_owned)
    }

    pub(super) fn file(&mut self, path: &str) -> Option<String> {
        let Some((dir, name)) = split(path) else { return direct_file(path) };
        self.directory(dir).file(path, dir, name)
    }

    pub(super) fn is_dir(&mut self, path: &str) -> bool {
        self.kind(path) == Kind::Dir
    }

    pub(super) fn is_file(&mut self, path: &str) -> bool {
        self.kind(path) == Kind::File
    }

    /// [`Self::is_file`] for a name few directories hold (each ancestor's `tsconfig.json`):
    /// a directory not listed yet is asked with one `stat`, and listed only when that finds
    /// a file whose spelling the kernel does not confirm, so a miss costs no listing of a
    /// large directory (`/private/tmp`).
    pub(super) fn is_file_sparse(&mut self, path: &str) -> bool {
        let Some((dir, name)) = split(path) else { return self.is_file(path) };
        let directory = self.directory(dir);
        if directory.entries.get().is_none() {
            #[cfg(target_os = "macos")]
            match type_and_spelling(path.as_bytes()) {
                Some((Kind::File, true)) => return true,
                Some((Kind::File, false)) | None => {}
                Some(_) => return false,
            }
            #[cfg(not(target_os = "macos"))]
            if !fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
                return false;
            }
        }
        match directory.entry(dir, name) {
            Kind::Probe => fs::metadata(path).is_ok_and(|meta| meta.is_file()),
            kind => kind == Kind::File,
        }
    }

    fn kind(&mut self, path: &str) -> Kind {
        if let Some((dir, name)) = split(path) {
            let kind = self.directory(dir).entry(dir, name);
            if kind != Kind::Probe { return kind; }
        }
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => Kind::File,
            Ok(meta) if meta.is_dir() => Kind::Dir,
            _ => Kind::Other,
        }
    }

    /// Batch all probes of an extension family against the same directory snapshot.
    pub(super) fn extensions(&mut self, base: &str, stem: &str, extensions: &[&str]) -> Option<String> {
        if extensions.is_empty() { return None; }
        let mut path = String::with_capacity(base.len() + stem.len() + 5);
        path.push_str(base);
        path.push_str(stem);
        let len = path.len();
        let slash = path.rfind('/');
        let listing = slash.map(|i| self.directory(&path[..i.max(1)]));
        for ext in extensions {
            path.truncate(len);
            path.push_str(ext);
            let found = match (slash, &listing) {
                (Some(i), Some(listing)) => listing.file(&path, &path[..i.max(1)], &path[i+1..]),
                _ => direct_file(&path),
            };
            if found.is_some() { return found; }
        }
        None
    }
}

fn split(path: &str) -> Option<(&str, &str)> {
    let i = path.rfind('/')?;
    let name = &path[i+1..];
    (!matches!(name, "" | "." | "..")).then(|| (&path[..i.max(1)], name))
}

fn direct_file(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    if let Some((kind, same)) = type_and_spelling(path.as_bytes()) {
        return (kind == Kind::File).then(|| if same { path.to_owned() } else { realpath(path) });
    }
    fs::metadata(path).ok()?.is_file().then(|| realpath(path))
}

pub(crate) fn canonical(path: &str) -> String {
    Probes::default().file(path).or_else(|| canonical_existing(path)).unwrap_or_else(|| path.to_owned())
}

/// `realpath(path)` as UTF-8 text, `None` when it fails or is not UTF-8; on macOS an absolute
/// path the kernel confirms as spelled is returned in one lookup ([`type_and_spelling`]).
pub(crate) fn real_path(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    if matches!(type_and_spelling(path.as_bytes()), Some((_, true))) { return Some(path.to_owned()); }
    fs::canonicalize(path).ok().and_then(|real| real.to_str().map(str::to_owned))
}

fn canonical_existing(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    if matches!(type_and_spelling(path.as_bytes()), Some((_, true))) { return Some(path.to_owned()); }
    fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned())
}

fn realpath(path: &str) -> String {
    fs::canonicalize(path).map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned())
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
    fn alias_and_symlink_probes_use_the_kernel_spelling_and_type() {
        let dir = std::env::temp_dir().join(format!("x2-probe-listing-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Entry.TS"), []).unwrap();
        std::os::unix::fs::symlink("not-created", dir.join("pick.tsx")).unwrap();
        fs::write(dir.join("café.ts"), []).unwrap();
        let mut probes = Probes::default();
        for name in ["Entry.TS", "entry.ts", "eNtRy.ts", "pick.tsx", "cafe\u{301}.ts"] {
            let path = dir.join(name);
            assert_eq!(probes.file(path.to_str().unwrap()), fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned()));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Without a listing, a sparse probe answers as the listing would: a regular file through
    /// symlinks, and a differently cased name only where the file system finds it.
    #[test]
    fn sparse_file_probes_answer_like_listings() {
        let dir = std::env::temp_dir().join(format!("x2-probe-sparse-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        fs::write(dir.join("tsconfig.json"), []).unwrap();
        fs::write(dir.join("JSConfig.json"), []).unwrap();
        fs::create_dir(dir.join("dir.json")).unwrap();
        std::os::unix::fs::symlink("tsconfig.json", dir.join("link.json")).unwrap();
        std::os::unix::fs::symlink("not-created", dir.join("gone.json")).unwrap();
        for name in ["tsconfig.json", "jsconfig.json", "JSConfig.json", "dir.json", "link.json", "gone.json", "missing.json"] {
            let path = dir.join(name);
            let expected = fs::metadata(&path).is_ok_and(|meta| meta.is_file());
            assert_eq!(Probes::default().is_file_sparse(path.to_str().unwrap()), expected, "{name}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
