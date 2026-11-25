//! The TS/JS store: a packed path index and shared, relocatable, verified blobs (ADR 0195).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use compiler::CodeUnit;
use compiler::cache::{self, Blob};
use objects::{Exc, Gc, PyResult};

use super::{CACHE_ENABLED, CACHE_HITS, CACHE_MISSES, CACHE_WRITES, USER_CACHE, bump, may_write_bytecode,
    prune_user_cache, pycache_prefix, read_open, write_atomically};
use crate::code::{self, Code};
use crate::sha2::Sha2;
use crate::{VmThread, import};

/// File identity as well as data timestamps: atomic replacement and edits that restore mtime
/// must invalidate the shortcut. An unstamped/virtual file can only hit by its content.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp([u64; 7]);

impl Stamp {
    /// Registry key stamp of an image read from a pack extent. No file has this identity.
    const PACKED: Self = Self([u64::MAX; 7]);
    /// Do not publish a metadata-only shortcut while a coarse filesystem could still
    /// timestamp another write with the very same tick. Content lookup remains available.
    fn past_write_tick(self) -> bool {
        SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| self.0[5] < now.as_secs())
    }

    fn of(metadata: &fs::Metadata) -> Option<Self> {
        metadata.is_file().then(|| Self([metadata.dev(), metadata.ino(), metadata.len(),
            metadata.mtime() as u64, metadata.mtime_nsec() as u64,
            metadata.ctime() as u64, metadata.ctime_nsec() as u64]))
    }
}

/// The bytes already read to recognize a compiled CLI carrier, plus a stable snapshot of
/// the file descriptor that supplied them. Never associate arbitrary bytes with a path stat.
pub(crate) struct TsInput {
    pub(crate) bytes: Vec<u8>,
    stamp: Option<Stamp>,
}

impl TsInput {
    pub(crate) const fn unstamped(bytes: Vec<u8>) -> Self {
        Self { bytes, stamp: None }
    }

    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let before = file.metadata().ok();
        Self::read_open(&file, before.as_ref())
    }

    fn read_open(file: &File, before: Option<&fs::Metadata>) -> io::Result<Self> {
        let stamp = before.and_then(Stamp::of).filter(|&stamp| *CACHE_ENABLED && stamp.past_write_tick());
        let bytes = read_open(file, before.map(fs::Metadata::len))?;
        let stamp = stamp.filter(|&stamp| file.metadata().ok().as_ref().and_then(Stamp::of) == Some(stamp));
        Ok(Self { bytes, stamp })
    }
}

type Digest = [u8; 32];

fn digest(inputs: &[&[u8]]) -> Digest {
    let mut sha = Sha2::new(256);
    for bytes in inputs {
        sha.update(bytes);
    }
    let mut out = [0; 32];
    sha.finish(&mut out);
    out
}

/// The TS code generator classifies a file by its last dot suffix (not by its path); JSX
/// also depends on tsconfig/NODE_ENV. Length delimit the extension before the option bytes.
fn recipe(filename: &str, variant: &[u8]) -> Digest {
    const CODEGEN: &[u8; 8] = include_bytes!(concat!(env!("OUT_DIR"), "/ts-codegen.hash"));
    let extension = filename.rsplit_once('.').map_or("", |(_, extension)| extension);
    digest(&[&cache::magic().to_le_bytes(), CODEGEN, &(extension.len() as u64).to_le_bytes(),
        extension.as_bytes(), variant])
}

fn directory(vm: &mut VmThread, path: &Path) -> Option<Cow<'static, Path>> {
    static USER_TS: LazyLock<Option<PathBuf>> = LazyLock::new(|| USER_CACHE.as_deref().map(|root| root.join("ts")));
    if !*CACHE_ENABLED { return None; }
    let format = || format!("{:016x}", cache::magic());
    let root = if let Some(prefix) = pycache_prefix(vm) {
        Cow::Owned(prefix.join(".x2-ts").join(format()))
    } else if let Some(user) = USER_TS.as_deref() {
        Cow::Borrowed(user)
    } else {
        Cow::Owned(path.parent()?.join("__pycache__").join(".x2-ts").join(format()))
    };
    // A relative cache must follow chdir, not share a registry namespace across directories.
    if root.is_absolute() { Some(root) } else { std::path::absolute(root.as_ref()).ok().map(Cow::Owned) }
}

fn entry_path(root: &Path, prefix: u8, key: &[u8]) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    // Both names use big-endian hex: a 64-bit path hash or a 256-bit object digest.
    let mut buf = [prefix; 65];
    let name = &mut buf[..1 + key.len() * 2];
    for (chunk, &byte) in name[1..].as_chunks_mut::<2>().0.iter_mut().zip(key) {
        *chunk = [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]];
    }
    root.join(std::str::from_utf8(name).expect("ASCII hex"))
}

/// One sparse, bounded index per cache root. The path hash selects a record;
/// neither a hash collision nor a torn concurrent write identifies a blob: the complete
/// recipe, file identity, and record checksum still have to match. Use positioned reads,
/// not mmap: truncating a mapped file behind another process can deliver SIGBUS.
struct Index {
    /// The record pair (set) this path selects.
    offset: u64,
    header: [u8; 88],
    /// The record a third colliding path evicts.
    victim: usize,
}

struct IndexFile {
    path: PathBuf,
    identity: (u64, u64),
    file: File,
    writable: bool,
}

impl IndexFile {
    const NAME: &str = "pack-v1";
    const MAGIC: &[u8; 8] = b"X2tspak1";
    const CONTENT_BASE: u64 = 65537 * Index::RECORD as u64;
    const DATA_BASE: u64 = Self::CONTENT_BASE + 65536 * 48;
    const MAX_PAYLOAD: u64 = 256 << 20;

    /// A writer replaces a missing or damaged pack as a unit (temporary file plus rename),
    /// so no process ever opens a pack without its header.
    fn open(root: &Path, writable: bool) -> Option<Self> {
        let path = root.join(Self::NAME);
        match Self::adopt(path.clone(), writable) {
            Ok(store) => Some(store),
            Err(true) if writable => {
                write_atomically(&path, Self::MAGIC)?;
                Self::adopt(path, writable).ok()
            }
            Err(_) => None,
        }
    }

    /// `Err(true)`: the pathname is missing or holds no pack, so a writer may replace it.
    fn adopt(path: PathBuf, writable: bool) -> Result<Self, bool> {
        let mut options = File::options();
        options.read(true).write(writable).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(&path).map_err(|err| err.kind() == io::ErrorKind::NotFound)?;
        let meta = file.metadata().map_err(|_| false)?;
        if !meta.is_file() { return Err(false); }
        let mut magic = [0; 8];
        if meta.nlink() != 1 || file.read_exact_at(&mut magic, 0).is_err() || magic != *Self::MAGIC {
            return Err(true);
        }
        Ok(Self { path, identity: (meta.dev(), meta.ino()), file, writable })
    }

    /// Whether the selected pathname still names this pack.
    fn is_current(&self) -> bool {
        fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| meta.nlink() == 1 && (meta.dev(), meta.ino()) == self.identity)
    }

    /// Each VM thread keeps one descriptor for its current root. Advertised extents are
    /// immutable and self-validating (like git packs), so a reader keeps using the pack it
    /// opened without a syscall per lookup. A writer follows a replaced pathname.
    fn with<T>(root: &Path, writable: bool, f: impl FnOnce(&Self) -> Option<T>) -> Option<T> {
        thread_local! { static CURRENT: RefCell<Option<IndexFile>> = const { RefCell::new(None) }; }
        CURRENT.with_borrow_mut(|current| {
            let reuse = current.as_ref().is_some_and(|store| store.path.parent() == Some(root)
                && (!writable || store.writable && store.is_current()));
            if !reuse { *current = Self::open(root, writable); }
            f(current.as_ref()?)
        })
    }

    fn content_slot(id: &Digest) -> u64 {
        Self::CONTENT_BASE + u64::from(u16::from_le_bytes([id[0], id[1]])) * 48
    }

    fn content(&self, id: &Digest) -> Option<Hint> {
        let mut bytes = [0; 48];
        self.file.read_exact_at(&mut bytes, Self::content_slot(id)).ok()?;
        Hint::decode(&bytes[..40], &bytes[40..], &bytes[..40])
    }

    /// A writer appends the entire immutable object before advertising its extent; the
    /// newest object owns a shared content slot. Only append allocation and its content
    /// slot need exclusion; readers never lock. A busy writer takes the loose object path.
    /// A full pack is replaced by an empty one, abandoning its objects as a unit.
    fn append(&self, id: Digest, bytes: &[u8]) -> Option<Hint> {
        struct Lock<'a>(&'a File);
        impl Drop for Lock<'_> {
            fn drop(&mut self) {
                // SAFETY: the file is open until after unlocking.
                unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
            }
        }
        // SAFETY: valid fd and a nonblocking advisory lock (never held across guest work).
        if unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return None; }
        let _lock = Lock(&self.file);
        let at = self.file.metadata().ok()?.len().max(Self::DATA_BASE);
        let end = at.checked_add(bytes.len() as u64)?;
        if end > Self::DATA_BASE + Self::MAX_PAYLOAD {
            // Another writer may have replaced it already; never discard its fresh pack.
            if self.is_current() { write_atomically(&self.path, Self::MAGIC); }
            return None;
        }
        let hint = Hint { id, at: u32::try_from(at).ok()?, len: u32::try_from(bytes.len()).ok()? };
        self.file.write_all_at(bytes, at).ok()?;
        let mut record = [0; 48];
        hint.encode(&mut record[..40]);
        let sum = cache::checksum(&record[..40]);
        record[40..].copy_from_slice(&sum.to_le_bytes());
        self.file.write_all_at(&record, Self::content_slot(&id)).ok()?;
        Some(hint)
    }
}

impl Index {
    const RECORD: usize = 136;

    fn new(path: &Path, recipe: &Digest, stamp: Stamp) -> Option<Self> {
        let absolute;
        let path = if path.is_absolute() { path } else {
            absolute = std::path::absolute(path).ok()?;
            &absolute
        };
        let hash = cache::fnv1a64(path.as_os_str().as_encoded_bytes());
        let mut header = [0; 88];
        header[..32].copy_from_slice(recipe);
        for (field, value) in header[32..].as_chunks_mut::<8>().0.iter_mut().zip(stamp.0) {
            *field = value.to_le_bytes();
        }
        let set = hash & 0x7fff;
        Some(Self { offset: (1 + 2 * set) * Self::RECORD as u64, header, victim: (hash >> 15) as usize & 1 })
    }

    /// Both records of the set in one read; bytes past the end of a young pack read as empty.
    fn set(&self, file: &File) -> Option<[[u8; Self::RECORD]; 2]> {
        let mut set = [[0; Self::RECORD]; 2];
        file.read_at(set.as_flattened_mut(), self.offset).ok()?;
        Some(set)
    }

    fn read(&self, file: &File) -> Option<Hint> {
        self.set(file)?.iter().filter(|record| record[..88] == self.header)
            .find_map(|record| Hint::decode(&record[88..128], &record[128..], &record[..128]))
    }

    /// Replaces this file's record (same recipe, device and inode), else an empty or
    /// damaged one, else the path's victim: two colliding paths keep their hints.
    fn write(&self, file: &File, hint: Hint) {
        let Some(set) = self.set(file) else { return };
        let way = (0..2).find(|&way| set[way][..48] == self.header[..48])
            .or_else(|| (0..2).find(|&way| set[way][128..] != cache::checksum(&set[way][..128]).to_le_bytes()))
            .unwrap_or(self.victim);
        let mut bytes = [0; Self::RECORD];
        bytes[..88].copy_from_slice(&self.header);
        hint.encode(&mut bytes[88..128]);
        let sum = cache::checksum(&bytes[..128]);
        bytes[128..].copy_from_slice(&sum.to_le_bytes());
        let _ = file.write_all_at(&bytes, self.offset + (way * Self::RECORD) as u64);
    }
}

#[derive(Clone, Copy)]
struct Hint {
    id: Digest,
    at: u32,
    len: u32,
}

impl Hint {
    const fn loose(id: Digest) -> Self { Self { id, at: 0, len: 0 } }

    fn encode(self, bytes: &mut [u8]) {
        bytes[..32].copy_from_slice(&self.id);
        bytes[32..36].copy_from_slice(&self.at.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.len.to_le_bytes());
    }

    fn decode(body: &[u8], checksum: &[u8], covered: &[u8]) -> Option<Self> {
        if checksum != cache::checksum(covered).to_le_bytes() { return None; }
        Some(Self {
            id: body[..32].try_into().ok()?,
            at: u32::from_le_bytes(body[32..36].try_into().ok()?),
            len: u32::from_le_bytes(body[36..40].try_into().ok()?),
        })
    }

    /// A live image of this root's object digest is the same validated code whichever
    /// pack extent supplied it, so the registry needs no pack stamp.
    fn load(self, store: &IndexFile, object: &Path) -> Option<Arc<BlobImage>> {
        let len = self.len as usize;
        let end = len.checked_sub(40)?;
        let at = u64::from(self.at);
        if at < IndexFile::DATA_BASE || at + u64::from(self.len) > IndexFile::DATA_BASE + IndexFile::MAX_PAYLOAD {
            return None;
        }
        if let Some(image) = BlobImage::lookup(object, Stamp::PACKED) { return Some(image); }
        let mut data = Vec::<u8>::new();
        data.try_reserve_exact(len).ok()?;
        // SAFETY: a successful pread initializes n bytes of our reserved space.
        let n = unsafe { libc::pread(store.file.as_raw_fd(), data.as_mut_ptr().cast(), len, at as libc::off_t) };
        if n != len as isize { return None; }
        unsafe { data.set_len(len) };
        if data[end..end+32] != self.id || data[end+32..] != cache::checksum(&data[..end]).to_le_bytes() { return None; }
        data.truncate(end);
        Some(BlobImage::publish(object, Stamp::PACKED, Blob::new(data).ok()?, true))
    }
}

/// Immutable bytes and unit index shared by deferred code shells. Only TS store images
/// have a registry key; ordinary .pyc and embedded loads have the same ownership without it.
pub(crate) struct BlobImage {
    blob: Blob,
    object: Option<Arc<Path>>,
}

impl std::ops::Deref for BlobImage {
    type Target = Blob;

    fn deref(&self) -> &Blob {
        &self.blob
    }
}

// The path includes both the chosen cache root and the full digest. A digest alone would
// let a blob read under a user-selected prefix supply code for a different prefix: a disk
// object's trailer identifies its source, but does not authenticate its code.
type LiveImages = HashMap<Arc<Path>, (Stamp, Weak<BlobImage>)>;
static LIVE: LazyLock<Mutex<LiveImages>> = LazyLock::new(|| Mutex::new(HashMap::new()));

impl BlobImage {
    pub(crate) fn private(blob: Blob) -> Arc<Self> {
        Arc::new(Self { blob, object: None })
    }

    fn lookup(path: &Path, stamp: Stamp) -> Option<Arc<Self>> {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (seen, weak) = live.get(path)?;
        if *seen == stamp { weak.upgrade() } else { None }
    }

    fn publish(path: &Path, stamp: Stamp, blob: Blob, from_disk: bool) -> Arc<Self> {
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        // Concurrent readers of the same snapshot converge. A compile always executes
        // its own output, even if another process raced our cache publication.
        if from_disk && let Some((seen, weak)) = live.get(path)
            && *seen == stamp && let Some(other) = weak.upgrade()
        {
            return other;
        }
        let path = Arc::<Path>::from(path);
        let image = Arc::new(Self { blob, object: Some(Arc::clone(&path)) });
        live.insert(path, (stamp, Arc::downgrade(&image)));
        image
    }
}

impl Drop for BlobImage {
    fn drop(&mut self) {
        let Some(path) = self.object.as_deref() else { return; };
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        // A racing publisher can already have replaced this registration.
        if live.get(path).is_some_and(|(_, weak)| std::ptr::eq(weak.as_ptr(), self)) {
            live.remove(path);
            if live.capacity() > 32 && live.len() < live.capacity() / 4 {
                live.shrink_to_fit();
            }
        }
    }
}

fn read_object(path: &Path, id: &Digest) -> Option<Arc<BlobImage>> {
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let stamp = Stamp::of(&metadata);
    if let Some(stamp) = stamp && let Some(image) = BlobImage::lookup(path, stamp) {
        return Some(image);
    }
    // Record this before reading. On a warm object even a coarse filesystem
    // cannot give a concurrent in-place write this earlier ctime tick. Publishing
    // under the observed stamp is then safe: a changed file won't hit that key.
    let past_tick = stamp.is_some_and(Stamp::past_write_tick);
    let size = usize::try_from(metadata.len()).ok()?;
    let end = size.checked_sub(40)?;
    u32::try_from(end).ok()?; // Blob offsets are u32s.
    // Read the complete regular-file extent plus room to detect growth in the same
    // syscall. fs::read reserves exactly the stat size, then makes another read at EOF.
    let limit = size.checked_add(1)?;
    let mut bytes = Vec::<u8>::new();
    bytes.try_reserve_exact(limit).ok()?;
    loop {
        let at = bytes.len();
        let request = (limit - at).min(libc::c_int::MAX as usize);
        // SAFETY: the fd stays open and `request` fits the vector's spare capacity.
        let n = unsafe { libc::read(file.as_raw_fd(), bytes.spare_capacity_mut().as_mut_ptr().cast(), request) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            return None;
        }
        if n == 0 {
            if at != size { return None; }
            break;
        }
        let n = n as usize;
        // SAFETY: read initialized these n <= request bytes.
        unsafe { bytes.set_len(at + n) };
        if bytes.len() > size { return None; }
        if bytes.len() == size && n < request { break; }
    }
    let (data, trailer) = bytes.split_at(end);
    let sum = cache::checksum(data);
    if trailer[..32] != *id || trailer[32..] != sum.to_le_bytes() { return None; }
    bytes.truncate(end);
    let blob = Blob::new(bytes).ok()?;
    Some(if let Some(stamp) = stamp
        && (past_tick || file.metadata().ok().as_ref().and_then(Stamp::of) == Some(stamp))
    {
        BlobImage::publish(path, stamp, blob, true)
    } else {
        BlobImage::private(blob)
    })
}

fn load_hit(vm: &mut VmThread, blob: Arc<BlobImage>, loose: Option<&Path>, root: &Path, path: &Path, filename: &str) -> PyResult<Gc<Code>> {
    bump(vm, &CACHE_HITS);
    if crate::program::flags(vm).verbose > 0 {
        let pack;
        let object = match loose { Some(path) => path, None => { pack = root.join(IndexFile::NAME); &pack } };
        eprintln!("# {} matches {}", object.display(), path.display());
        eprintln!("# code object from '{}'", object.display());
    }
    code::load_named_blob(vm, blob, Some(filename))
}

/// Stat-index hits neither open nor hash imported source. A checkout copy or changed file
/// reads the source once and probes its content ID before ever calling the TS compiler.
pub(crate) fn compile_ts_module(
    vm: &mut VmThread, path: &Path, filename: &str, variant: &[u8], source: Option<TsInput>,
    compile: impl FnOnce(&mut VmThread, Vec<u8>) -> PyResult<CodeUnit>,
) -> PyResult<Gc<Code>> {
    let Some(root) = directory(vm, path) else {
        let bytes = match source {
            Some(input) => input.bytes,
            None => fs::read(path).map_err(|error| import::os_error(&mut vm.rt, error, path))?,
        };
        let unit = compile(vm, bytes)?;
        return code::load_owned(vm, unit);
    };
    let recipe = recipe(filename, variant);
    let metadata = if source.is_none() { fs::metadata(path).ok() } else { None };
    let stamp = source.as_ref().and_then(|input| input.stamp).or_else(|| metadata.as_ref().and_then(Stamp::of));
    let index = stamp.and_then(|stamp| Index::new(path, &recipe, stamp));
    // Return the open store to TLS before entering any reentrant VM work.
    if let Some((image, location)) = index.as_ref().and_then(|index| IndexFile::with(&root, false, |store| {
        let hint = index.read(&store.file)?;
        let object = entry_path(&root, b'o', &hint.id);
        if hint.len != 0 {
            Some((hint.load(store, &object)?, None))
        } else {
            Some((read_object(&object, &hint.id)?, Some(object)))
        }
    })) {
        return load_hit(vm, image, location.as_deref(), &root, path, filename);
    }

    let input = match source {
        Some(input) => input,
        None => File::open(path).and_then(|file| TsInput::read_open(&file, metadata.as_ref()))
            .map_err(|error| import::os_error(&mut vm.rt, error, path))?,
    };
    let index = index.filter(|_| input.stamp.is_some());
    let id = digest(&[&recipe, &input.bytes]);
    let object = entry_path(&root, b'o', &id);
    let packed = IndexFile::with(&root, false, |store| {
        let hint = store.content(&id)?;
        if hint.id != id { return None; }
        Some((hint.load(store, &object)?, hint))
    });
    let hit = packed.or_else(|| Some((read_object(&object, &id)?, Hint::loose(id))));
    if let Some((image, hint)) = hit {
        if let Some(index) = &index && may_write_bytecode(vm) {
            IndexFile::with(&root, true, |store| Some(index.write(&store.file, hint)));
        }
        return load_hit(vm, image, (hint.len == 0).then_some(object.as_path()), &root, path, filename);
    }
    bump(vm, &CACHE_MISSES);
    let unit = compile(vm, input.bytes)?;
    let verbose = crate::program::flags(vm).verbose > 0;
    if verbose { eprintln!("# code object from {}", path.display()); }
    if !may_write_bytecode(vm) || compiler::verify(&unit).is_err() { return code::load_owned(vm, unit); }

    let mut bytes = cache::encode_js_module(&unit);
    let end = bytes.len();
    let sum = cache::checksum(&bytes);
    bytes.extend_from_slice(&id);
    bytes.extend_from_slice(&sum.to_le_bytes());
    let fresh = USER_CACHE.as_deref().filter(|user| root.parent() == Some(*user) && !user.is_dir());
    let packed = IndexFile::with(&root, true, |store| {
        let hint = store.append(id, &bytes)?;
        if let Some(index) = &index { index.write(&store.file, hint); }
        Some(())
    }).is_some();
    let loose = if packed { None } else { write_atomically(&object, &bytes) };
    if packed || loose.is_some() {
        if let Some(user) = fresh { prune_user_cache(user); }
        if !packed && let Some(index) = index {
            IndexFile::with(&root, true, |store| Some(index.write(&store.file, Hint::loose(id))));
        }
        bump(vm, &CACHE_WRITES);
        if verbose {
            let location = if packed { root.join(IndexFile::NAME) } else { object.clone() };
            eprintln!("# created '{}'", location.display());
        }
    }
    bytes.truncate(end);
    let blob = Blob::new(bytes).map_err(|error| vm.rt.raise(Exc::SystemError, format_args!("{error}")))?;
    let image = if packed {
        BlobImage::publish(&object, Stamp::PACKED, blob, false)
    } else if let Some(stamp) = loose.and_then(|file| file.metadata().ok()).as_ref().and_then(Stamp::of) {
        BlobImage::publish(&object, stamp, blob, false)
    } else {
        BlobImage::private(blob)
    };
    code::load_named_blob(vm, image, Some(filename))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_index_checks_collisions_damage_and_cache_root() {
        let dir = std::env::temp_dir().join(format!("x2-packed-index-{}", std::process::id()));
        let a = dir.join("a");
        let b = dir.join("b");
        let one = Index { offset: 136, header: [7; 88], victim: 0 };
        let two = Index { offset: 136, header: [8; 88], victim: 0 };
        let three = Index { offset: 136, header: [9; 88], victim: 1 };
        let id = [5; 32];
        IndexFile::with(&a, true, |store| Some(one.write(&store.file, Hint::loose(id)))).unwrap();
        assert_eq!(IndexFile::with(&a, false, |store| one.read(&store.file)).unwrap().id, id);
        assert!(IndexFile::with(&b, false, |store| one.read(&store.file)).is_none());
        IndexFile::with(&a, true, |store| {
            // Two colliding paths share a set; a third evicts its victim.
            assert!(two.read(&store.file).is_none());
            two.write(&store.file, Hint::loose(id));
            assert!(one.read(&store.file).is_some());
            three.write(&store.file, Hint::loose(id));
            assert!(one.read(&store.file).is_some());
            assert!(two.read(&store.file).is_none());
            // A newer stamp of the same file replaces its own record, not the other path's.
            let mut newer = one.header;
            newer[80] ^= 1;
            let edited = Index { offset: 136, header: newer, victim: 1 };
            edited.write(&store.file, Hint::loose(id));
            assert!(one.read(&store.file).is_none());
            assert!(three.read(&store.file).is_some());
            store.file.write_all_at(&[0; 32], three.offset + 136 + 88).unwrap();
            assert!(three.read(&store.file).is_none());
            edited.write(&store.file, Hint::loose(id));
            store.file.set_len(8).unwrap();
            assert!(edited.read(&store.file).is_none());
            Some(())
        }).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn packed_bytes_reject_competing_writes_replaced_objects_and_moved_indexes() {
        let dir = std::env::temp_dir().join(format!("x2-packed-bytes-{}", std::process::id()));
        let id = [3; 32];
        let object = entry_path(&dir, b'o', &id);
        let embedded = include_bytes!(concat!(env!("OUT_DIR"), "/_bootstrap_external.x2c"));
        // SAFETY: this executable's build indexed this image.
        let blob = unsafe { Blob::from_embedded(embedded) };
        let mut bytes = blob.bytes().to_vec();
        let sum = cache::checksum(&bytes);
        bytes.extend_from_slice(&id);
        bytes.extend_from_slice(&sum.to_le_bytes());
        let hint = IndexFile::with(&dir, true, |store| store.append(id, &bytes)).unwrap();
        let load = || IndexFile::with(&dir, false, |store| hint.load(store, &object));
        assert_eq!(load().unwrap().bytes(), blob.bytes());
        // Separately opened writer descriptors must not interleave appends. A busy writer
        // takes loose storage instead; a colliding writer owns the content slot from then
        // on, without harming the older object's extent.
        IndexFile::with(&dir, true, |store| {
            assert_eq!(unsafe { libc::flock(store.file.as_raw_fd(), libc::LOCK_EX) }, 0);
            std::thread::scope(|scope| {
                scope.spawn(|| assert!(IndexFile::with(&dir, true, |s| s.append(id, &bytes)).is_none()));
            });
            assert_eq!(unsafe { libc::flock(store.file.as_raw_fd(), libc::LOCK_UN) }, 0);
            let mut other = id;
            other[31] ^= 1;
            assert!(store.append(other, &bytes).is_some());
            assert_eq!(store.content(&id).unwrap().id, other);
            Some(())
        }).unwrap();
        assert_eq!(load().unwrap().bytes(), blob.bytes());
        let pack = dir.join(IndexFile::NAME);
        let file = File::options().write(true).open(&pack).unwrap();
        file.write_all_at(&[0], hint.at.into()).unwrap();
        assert!(load().is_none());
        file.write_all_at(&bytes, hint.at.into()).unwrap();
        assert!(load().is_some());
        // A reader keeps the validated pack it opened; a writer follows the replacement.
        fs::rename(&pack, dir.join("old")).unwrap();
        fs::write(&pack, IndexFile::MAGIC).unwrap();
        assert!(load().is_some());
        let identity = IndexFile::with(&dir, true, |store| Some(store.identity)).unwrap();
        assert_eq!(identity.1, fs::metadata(&pack).unwrap().ino());
        assert!(load().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writers_replace_damaged_and_full_packs_as_units() {
        let dir = std::env::temp_dir().join(format!("x2-packed-replace-{}", std::process::id()));
        let pack = dir.join(IndexFile::NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::write(&pack, b"garbage!").unwrap();
        assert!(IndexFile::with(&dir, false, |_| Some(())).is_none());
        let first = IndexFile::with(&dir, true, |store| Some(store.identity)).unwrap();
        assert_eq!(fs::read(&pack).unwrap(), IndexFile::MAGIC);
        // A full pack's next append goes loose and leaves an empty pack in its place.
        let id = [4; 32];
        let bytes = [0; 64];
        IndexFile::with(&dir, true, |store| {
            store.file.set_len(IndexFile::DATA_BASE + IndexFile::MAX_PAYLOAD - 8).unwrap();
            assert!(store.append(id, &bytes).is_none());
            Some(())
        }).unwrap();
        assert_ne!(fs::metadata(&pack).unwrap().ino(), first.1);
        assert_eq!(fs::read(&pack).unwrap(), IndexFile::MAGIC);
        let hint = IndexFile::with(&dir, true, |store| store.append(id, &bytes)).unwrap();
        assert_eq!(u64::from(hint.at), IndexFile::DATA_BASE);
        // A directory in its place is unavailable, not replaceable.
        fs::remove_file(&pack).unwrap();
        fs::create_dir(&pack).unwrap();
        assert!(IndexFile::with(&dir, true, |_| Some(())).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn path_hint_binds_source_and_codegen_recipe() {
        let dir = std::env::temp_dir().join(format!("x2-packed-recipe-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("view.tsx");
        let stamp = Stamp([1; 7]);
        let key = recipe("view.tsx", b"react");
        let first = Index::new(&source, &key, stamp).unwrap();
        let id = [9; 32];
        let store = IndexFile::open(&dir, true).unwrap();
        first.write(&store.file, Hint::loose(id));
        assert_eq!(first.read(&store.file).unwrap().id, id);
        let mut edited = stamp;
        edited.0[6] += 1; // even when size, inode and mtime are unchanged
        assert!(Index::new(&source, &key, edited).unwrap().read(&store.file).is_none());
        assert!(Index::new(&source, &recipe("view.tsx", b"react-jsx"), stamp).unwrap().read(&store.file).is_none());
        let mut rebuilt = key;
        rebuilt[0] ^= 1; // a different compiler/bytecode fingerprint
        assert!(Index::new(&source, &rebuilt, stamp).unwrap().read(&store.file).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_images_are_scoped_to_the_object_and_die_with_the_last_owner() {
        let dir = std::env::temp_dir().join(format!("x2-live-image-{}-{}",
            std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let a = dir.join("a");
        let b = dir.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let id = digest(&[b"live-image"]);
        let a = entry_path(&a, b'o', &id);
        let b = entry_path(&b, b'o', &id);
        let embedded = include_bytes!(concat!(env!("OUT_DIR"), "/_bootstrap_external.x2c"));
        // SAFETY: this executable's build indexed this image.
        let blob = unsafe { Blob::from_embedded(embedded) };
        let mut object = blob.bytes().to_vec();
        let sum = cache::checksum(&object);
        object.extend_from_slice(&id);
        object.extend_from_slice(&sum.to_le_bytes());
        fs::write(&a, &object).unwrap();
        fs::hard_link(&a, &b).unwrap(); // even file identity and digest match across roots

        let first = read_object(&a, &id).unwrap();
        assert!(Arc::ptr_eq(&first, &read_object(&a, &id).unwrap()));
        assert!(!Arc::ptr_eq(&first, &read_object(&b, &id).unwrap()));

        let replacement = dir.join("replacement");
        fs::write(&replacement, b"broken").unwrap();
        fs::rename(&replacement, &a).unwrap();
        assert!(read_object(&a, &id).is_none());
        fs::write(&replacement, object).unwrap();
        fs::rename(&replacement, &a).unwrap();
        let second = read_object(&a, &id).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        drop(first);
        assert!(Arc::ptr_eq(&second, &read_object(&a, &id).unwrap()));
        let weak = Arc::downgrade(&second);
        drop(second);
        assert!(weak.upgrade().is_none());
        assert!(!LIVE.lock().unwrap().contains_key(a.as_path()));
        fs::remove_dir_all(dir).unwrap();
    }
}
