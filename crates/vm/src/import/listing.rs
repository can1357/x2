//! Directory listings for `FileFinder._fill_cache()`, shared by every interpreter of the process.
//!
//! A listing is the names `os.listdir` gives for one directory, read in one pass (`readdir`,
//! no allocation per entry) into one byte buffer. The process keeps the last listing of each
//! directory with the directory's modification stamp. A finder whose directory has the same
//! stamp reuses it instead of reading the directory again: the finders of other interpreters
//! (subinterpreters, workers) and a second finder of one directory in one interpreter.
//!
//! A listing is reused only when the directory had not changed for a while when it was read
//! (its stamp is more than [`SETTLED`] older than the listing): a file created within the
//! file system's timestamp granularity of an earlier change leaves the stamp as it was, so a
//! listing read that close to a change may miss it. `importlib.invalidate_caches()` (each
//! finder's `invalidate_caches`) forgets the listing of the finder's directory, so the next
//! one reads it again, as CPython's finder does.

use std::collections::HashMap;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::{CStr, CString};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// A directory's modification time and identity (`st_mtime` with nanoseconds, `st_dev`,
/// `st_ino`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    seconds: i64,
    nanoseconds: i64,
    device: u64,
    inode: u64,
}

impl Stamp {
    /// The stamp of the directory `metadata` describes.
    #[cfg(unix)]
    pub(super) fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            seconds: metadata.mtime(),
            nanoseconds: metadata.mtime_nsec(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    /// The stamp of the directory `metadata` describes (its modification time only).
    #[cfg(not(unix))]
    pub(super) fn of(metadata: &std::fs::Metadata) -> Self {
        let since = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .unwrap_or_default();
        Self {
            seconds: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
            nanoseconds: i64::from(since.subsec_nanos()),
            device: 0,
            inode: 0,
        }
    }

    /// The modification time.
    fn time(self) -> Option<SystemTime> {
        let seconds = u64::try_from(self.seconds).ok()?;
        let nanoseconds = u32::try_from(self.nanoseconds).ok()?;
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanoseconds))
    }
}

/// How long before a listing a directory's last change must lie for the listing to be reused.
const SETTLED: Duration = Duration::from_secs(2);

/// The names of one directory, without `.` and `..`, in the order `readdir` gave them.
#[derive(Debug, Default)]
pub(super) struct Listing {
    /// Every name's bytes, back to back.
    bytes: Box<[u8]>,
    /// The end of each name in `bytes`.
    ends: Box<[u32]>,
}

impl Listing {
    /// The names, as `OsStr::as_encoded_bytes` spells them.
    pub(super) fn names(&self) -> impl ExactSizeIterator<Item = &[u8]> + '_ {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let name = &self.bytes[start..end as usize];
            start = end as usize;
            name
        })
    }

    /// Reads `directory` (`std::fs::read_dir`, on targets without the `readdir` path).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn read(directory: &Path) -> io::Result<Self> {
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            bytes.extend_from_slice(entry?.file_name().as_encoded_bytes());
            ends.push(u32::try_from(bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?);
        }
        Ok(Self { bytes: bytes.into_boxed_slice(), ends: ends.into_boxed_slice() })
    }

    /// Reads `directory` (`opendir`/`readdir`).
    #[cfg(target_os = "macos")]
    fn read(directory: &Path) -> io::Result<Self> {
        let path = CString::new(directory.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `path` is NUL-terminated.
        let stream = unsafe { libc::opendir(path.as_ptr()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        /// Closes the stream on every return path.
        struct Stream(*mut libc::DIR);
        impl Drop for Stream {
            fn drop(&mut self) {
                // SAFETY: the stream is open and closed only here.
                unsafe { libc::closedir(self.0) };
            }
        }
        let stream = Stream(stream);
        let mut listing = Builder::default();
        loop {
            set_errno(0);
            // SAFETY: the stream is open; the entry stays valid until the next call.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                if error.raw_os_error().is_some_and(|code| code != 0) {
                    return Err(error);
                }
                break;
            }
            // SAFETY: `d_name` is a NUL-terminated name inside the live entry.
            listing.push(unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes())?;
        }
        Ok(listing.finish())
    }

    /// Reads `directory` with `getdents64` into one buffer: no per-entry call into libc.
    #[cfg(target_os = "linux")]
    fn read(directory: &Path) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let path = CString::new(directory.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `path` is NUL-terminated.
        let fd = unsafe {
            libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and is owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut listing = Builder::default();
        loop {
            // SAFETY: `buffer` is writable for its length; the kernel fills whole records.
            let filled = unsafe {
                libc::syscall(libc::SYS_getdents64, fd.as_raw_fd(), buffer.as_mut_ptr(), buffer.len())
            };
            if filled < 0 {
                return Err(io::Error::last_os_error());
            }
            if filled == 0 {
                break;
            }
            let filled = usize::try_from(filled).expect("positive");
            let mut at = 0;
            // `struct linux_dirent64`: d_ino (8), d_off (8), d_reclen (2), d_type (1), d_name.
            while at + 19 <= filled {
                let length = usize::from(u16::from_ne_bytes([buffer[at + 16], buffer[at + 17]]));
                if length < 19 || at + length > filled {
                    return Err(io::Error::from(io::ErrorKind::InvalidData));
                }
                let record = &buffer[at + 19..at + length];
                // The name ends at its NUL (`memchr`); padding follows it.
                let name = CStr::from_bytes_until_nul(record).map_or(record, CStr::to_bytes);
                listing.push(name)?;
                at += length;
            }
        }
        Ok(listing.finish())
    }
}

/// A [`Listing`] being read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct Builder {
    bytes: Vec<u8>,
    ends: Vec<u32>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Builder {
    /// Adds `name` unless it is `.` or `..`.
    fn push(&mut self, name: &[u8]) -> io::Result<()> {
        if name == b"." || name == b".." {
            return Ok(());
        }
        self.bytes.extend_from_slice(name);
        self.ends
            .push(u32::try_from(self.bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?);
        Ok(())
    }

    /// The listing read.
    fn finish(self) -> Listing {
        Listing { bytes: self.bytes.into_boxed_slice(), ends: self.ends.into_boxed_slice() }
    }
}

/// Sets this thread's `errno`.
#[cfg(target_os = "macos")]
fn set_errno(value: libc::c_int) {
    // SAFETY: the calling thread's `errno` location.
    unsafe {
        *libc::__error() = value;
    }
}

/// The last listing of each directory, with the stamp the directory had and whether the
/// listing may be reused (the directory had settled when it was read).
type Listings = HashMap<Box<[u8]>, (Stamp, bool, Arc<Listing>)>;

static LISTINGS: Mutex<Option<Listings>> = Mutex::new(None);

fn listings() -> std::sync::MutexGuard<'static, Option<Listings>> {
    LISTINGS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The listing of `directory`, whose stamp is `stamp` (when the caller has it): the process's
/// listing when it has this stamp and may be reused, else a new one, which then becomes the
/// process's.
///
/// # Errors
/// What opening or reading the directory reports.
pub(super) fn list(directory: &Path, stamp: Option<Stamp>) -> io::Result<Arc<Listing>> {
    let key = directory.as_os_str().as_encoded_bytes();
    if let Some(stamp) = stamp
        && let Some((known, true, listing)) = listings().as_ref().and_then(|map| map.get(key))
        && *known == stamp
    {
        return Ok(Arc::clone(listing));
    }
    let listing = Arc::new(Listing::read(directory)?);
    if let Some(stamp) = stamp {
        let settled = stamp
            .time()
            .and_then(|changed| SystemTime::now().duration_since(changed).ok())
            .is_some_and(|age| age > SETTLED);
        listings()
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), (stamp, settled, Arc::clone(&listing)));
    }
    Ok(listing)
}

/// Forgets the process's listing of `directory` (`invalidate_caches`).
pub(super) fn forget(directory: &Path) {
    if let Some(map) = listings().as_mut() {
        map.remove(directory.as_os_str().as_encoded_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::{Stamp, forget, list};
    use std::fs;

    #[test]
    fn listings_are_reused_until_the_directory_changes_or_is_forgotten() {
        let directory = std::env::temp_dir().join(format!("x2-listing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("a.py"), "").unwrap();
        let names = |listing: &super::Listing| {
            let mut names: Vec<Vec<u8>> = listing.names().map(<[u8]>::to_vec).collect();
            names.sort();
            names
        };
        // A settled directory: its stamp says it changed long ago.
        let old = Stamp { seconds: 1, nanoseconds: 0, device: 0, inode: 0 };
        let first = list(&directory, Some(old)).unwrap();
        assert_eq!(names(&first), [b"a.py".to_vec()]);
        fs::write(directory.join("b.py"), "").unwrap();
        let same = list(&directory, Some(old)).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &same), "same stamp, settled: reused");
        let newer = Stamp { seconds: 2, ..old };
        assert_eq!(names(&list(&directory, Some(newer)).unwrap()), [b"a.py".to_vec(), b"b.py".to_vec()]);
        fs::write(directory.join("c.py"), "").unwrap();
        forget(&directory);
        assert_eq!(names(&list(&directory, Some(newer)).unwrap()).len(), 3, "forgotten: read again");
        // A directory that just changed is read again even with the same stamp.
        let now = Stamp::of(&fs::metadata(&directory).unwrap());
        let fresh = list(&directory, Some(now)).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&fresh, &list(&directory, Some(now)).unwrap()));
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let error = list(std::path::Path::new("/nonexistent/x2-listing"), None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
