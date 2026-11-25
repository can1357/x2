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

/// One sparse, bounded index per cache root. The path hash selects a 128-byte slot;
/// neither a hash collision nor a torn concurrent write identifies a blob: the complete
/// recipe, file identity, and record checksum still have to match. Use positioned reads,
/// not mmap: truncating a mapped file behind another process can deliver SIGBUS.
struct Index {
    offset: u64,
    header: [u8; 88],
}

struct IndexFile {
    root: PathBuf,
    file: File,
    writable: bool,
}

impl IndexFile {
    const MAGIC: &[u8; 8] = b"X2tsidx1";

    fn open(root: &Path, writable: bool) -> Option<Self> {
        let path = root.join("index-v1");
        let mut options = File::options();
        options.read(true).write(writable).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(err) if writable && err.kind() == io::ErrorKind::NotFound => {
                // Object publication has already created the directory. Never follow or
                // overwrite an unrelated file placed at the index name.
                let file = options.create_new(true).mode(0o600).open(path).ok()?;
                file.write_all_at(Self::MAGIC, 0).ok()?;
                file
            }
            _ => return None,
        };
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 { return None; }
        let mut magic = [0; 8];
        file.read_exact_at(&mut magic, 0).ok()?;
        (magic == *Self::MAGIC).then(|| Self { root: root.into(), file, writable })
    }

    /// Keep only the current root, even when a program repeatedly changes pycache_prefix.
    fn with<T>(root: &Path, writable: bool, f: impl FnOnce(&File) -> T) -> Option<T> {
        thread_local! { static CURRENT: RefCell<Option<IndexFile>> = const { RefCell::new(None) }; }
        CURRENT.with_borrow_mut(|current| {
            if !current.as_ref().is_some_and(|index| index.root == root && (!writable || index.writable)) {
                *current = Self::open(root, writable);
            }
            Some(f(&current.as_ref()?.file))
        })
    }
}

impl Index {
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
        Some(Self { offset: (1 + (hash & 0xffff)) * 128, header })
    }

    fn read(&self, root: &Path) -> Option<Digest> {
        let mut bytes = [0; 128];
        IndexFile::with(root, false, |file| file.read_exact_at(&mut bytes, self.offset))?.ok()?;
        (bytes[..88] == self.header && bytes[120..] == cache::checksum(&bytes[..120]).to_le_bytes())
            .then(|| bytes[88..120].try_into().expect("digest"))
    }

    fn write(&self, root: &Path, id: &Digest) {
        let mut bytes = [0; 128];
        bytes[..88].copy_from_slice(&self.header);
        bytes[88..120].copy_from_slice(id);
        let sum = cache::checksum(&bytes[..120]);
        bytes[120..].copy_from_slice(&sum.to_le_bytes());
        let _ = IndexFile::with(root, true, |file| file.write_all_at(&bytes, self.offset));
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
    if trailer[..32] != *id || trailer[32..] != cache::checksum(data).to_le_bytes() { return None; }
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

fn load_hit(vm: &mut VmThread, blob: Arc<BlobImage>, object: &Path, path: &Path, filename: &str) -> PyResult<Gc<Code>> {
    bump(vm, &CACHE_HITS);
    if crate::program::flags(vm).verbose > 0 {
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
    let indexed_id = index.as_ref().and_then(|index| index.read(&root));
    if let Some(id) = indexed_id {
        let object = entry_path(&root, b'o', &id);
        if let Some(blob) = read_object(&object, &id) { return load_hit(vm, blob, &object, path, filename); }
    }

    let input = match source {
        Some(input) => input,
        None => File::open(path).and_then(|file| TsInput::read_open(&file, metadata.as_ref()))
            .map_err(|error| import::os_error(&mut vm.rt, error, path))?,
    };
    let index = index.filter(|_| input.stamp.is_some());
    let id = digest(&[&recipe, &input.bytes]);
    let object = entry_path(&root, b'o', &id);
    // If the index pointed to this ID, its object already failed validation or was missing.
    if indexed_id != Some(id) && let Some(blob) = read_object(&object, &id) {
        if let Some(index) = &index && may_write_bytecode(vm) { index.write(&root, &id); }
        return load_hit(vm, blob, &object, path, filename);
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
    let published = write_atomically(&object, &bytes);
    if published.is_some() {
        if let Some(user) = fresh { prune_user_cache(user); }
        if let Some(index) = index { index.write(&root, &id); }
        bump(vm, &CACHE_WRITES);
        if verbose { eprintln!("# created '{}'", object.display()); }
    }
    bytes.truncate(end);
    let blob = Blob::new(bytes).map_err(|error| vm.rt.raise(Exc::SystemError, format_args!("{error}")))?;
    let stamp = published.and_then(|file| file.metadata().ok()).as_ref().and_then(Stamp::of);
    let image = if let Some(stamp) = stamp {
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
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let one = Index { offset: 128, header: [7; 88] };
        let two = Index { offset: 128, header: [8; 88] };
        let id = [5; 32];
        one.write(&a, &id);
        assert_eq!(one.read(&a), Some(id));
        assert!(one.read(&b).is_none());
        assert!(two.read(&a).is_none());
        two.write(&a, &id);
        assert!(one.read(&a).is_none());
        let file = File::options().write(true).open(a.join("index-v1")).unwrap();
        file.write_all_at(&[0; 32], two.offset + 88).unwrap();
        assert!(two.read(&a).is_none());
        file.set_len(8).unwrap();
        assert!(two.read(&a).is_none());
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
