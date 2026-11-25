//! Filesystem probes shared by the candidates of one module resolution. Probe exact names
//! in precedence order, including extension candidates. A resolution tries only a handful
//! of siblings; enumerating their whole directory on every import costs more than the stats.
//! The OS handles case, normalization, permissions and symlinks. No answers survive the request.

use std::fs;
use frontend::hash::FastMap;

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
        for extension in extensions {
            candidate.truncate(len);
            candidate.push_str(extension);
            if self.is_file(&candidate) {
                return Some(candidate);
            }
        }
        None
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
        let kind = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => Kind::File,
            Ok(meta) if meta.is_dir() => Kind::Dir,
            _ => Kind::Other,
        };
        // An exact file ends the simple-import path: don't allocate a map or copy its name.
        if kind != Kind::File || !self.stats.is_empty() {
            self.stats.insert(path.into(), kind);
        }
        kind
    }
}

/// `path` with symbolic links resolved, or itself when that fails.
pub(crate) fn canonical(path: &str) -> String {
    #[cfg(target_os = "macos")]
    if already_canonical(path.as_bytes()) {
        return path.to_owned();
    }
    fs::canonicalize(path).map_or_else(|_| path.to_owned(), |real| real.to_string_lossy().into_owned())
}

/// Darwin's `realpath` walks every path component even for the ordinary absolute paths
/// most imports resolve to. The kernel can confirm one of those in one lookup. Never
/// substitute a *different* kernel path: e.g. firmlink aliases can differ from realpath.
#[cfg(target_os = "macos")]
fn already_canonical(path: &[u8]) -> bool {
    const MAX: usize = libc::PATH_MAX as usize;
    if path.first() != Some(&b'/') || path.len() >= MAX {
        return false;
    }
    let mut name = [0_u8; MAX];
    name[..path.len()].copy_from_slice(path);
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_FULLPATH,
        volattr: 0, dirattr: 0, fileattr: 0, forkattr: 0,
    };
    // The result is a length, an attrreference (relative offset, NUL-inclusive length),
    // then the path. Decline any other layout, including truncated results.
    #[repr(C)]
    struct ResultPath {
        size: u32,
        reference: libc::attrreference_t,
        text: [u8; MAX],
    }
    let mut output = core::mem::MaybeUninit::<ResultPath>::uninit();
    // SAFETY: `name` is terminated, `attrs` requests exactly one variable-length field,
    // and the aligned output has room for the header and a maximum-length path.
    unsafe {
        let buf = output.as_mut_ptr();
        if libc::getattrlist(name.as_ptr().cast(), (&raw mut attrs).cast(), buf.cast(), size_of::<ResultPath>(), 0) != 0 {
            return false;
        }
        let bytes = (*buf).size as usize;
        let start = core::mem::offset_of!(ResultPath, text);
        bytes >= start + path.len() + 1 && bytes <= size_of::<ResultPath>()
            && (*buf).reference.attr_dataoffset as usize == size_of::<libc::attrreference_t>()
            && (*buf).reference.attr_length as usize == path.len() + 1
            && core::slice::from_raw_parts((&raw const (*buf).text).cast::<u8>(), path.len() + 1) == &name[..=path.len()]
    }
}
