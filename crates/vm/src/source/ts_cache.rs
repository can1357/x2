//! The TS/JS store: a small per-path index and shared, relocatable, verified blobs (ADR 0195).

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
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

fn directory(vm: &mut VmThread, path: &Path) -> Option<PathBuf> {
    if !*CACHE_ENABLED { return None; }
    let format = || format!("{:016x}", cache::magic());
    Some(if let Some(prefix) = pycache_prefix(vm) {
        prefix.join(".x2-ts").join(format())
    } else if let Some(user) = USER_CACHE.as_deref() {
        user.join("ts")
    } else {
        path.parent()?.join("__pycache__").join(".x2-ts").join(format())
    })
}

fn object_path(root: &Path, id: &Digest) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = [b'o'; 65];
    for (chunk, &byte) in name[1..].as_chunks_mut::<2>().0.iter_mut().zip(id) {
        *chunk = [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]];
    }
    root.join(std::str::from_utf8(&name).expect("ASCII hex"))
}

/// Small fixed-size index; its filename hash only selects a candidate. The full stat and
/// compiler identity plus a checksum guard its object ID. Separate index/object renames are
/// safe: publish the object first, and a missing or damaged target is just a miss.
struct Index {
    path: PathBuf,
    header: [u8; 88], // compiler recipe, then seven little-endian stat fields
}

impl Index {
    fn new(root: &Path, path: &Path, recipe: &Digest, stamp: Stamp) -> Option<Self> {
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
        Some(Self { path: root.join(format!("p{hash:016x}")), header })
    }

    fn read(&self) -> Option<Digest> {
        let mut bytes = [0; 128];
        File::open(&self.path).ok()?.read_exact(&mut bytes).ok()?;
        (bytes[..88] == self.header && bytes[120..] == cache::checksum(&bytes[..120]).to_le_bytes())
            .then(|| bytes[88..120].try_into().expect("digest"))
    }

    fn write(&self, id: &Digest) {
        let mut bytes = [0; 128];
        bytes[..88].copy_from_slice(&self.header);
        bytes[88..120].copy_from_slice(id);
        let sum = cache::checksum(&bytes[..120]);
        bytes[120..].copy_from_slice(&sum.to_le_bytes());
        write_atomically(&self.path, &bytes);
    }
}

fn read_object(path: &Path, id: &Digest) -> Option<Blob> {
    let mut bytes = fs::read(path).ok()?;
    let end = bytes.len().checked_sub(40)?;
    let (data, trailer) = bytes.split_at(end);
    if trailer[..32] != *id || trailer[32..] != cache::checksum(data).to_le_bytes() { return None; }
    bytes.truncate(end);
    Blob::new(bytes).ok()
}

fn load_hit(vm: &mut VmThread, blob: Blob, object: &Path, path: &Path, filename: &str) -> PyResult<Gc<Code>> {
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
    let index = stamp.and_then(|stamp| Index::new(&root, path, &recipe, stamp));
    if let Some(id) = index.as_ref().and_then(Index::read) {
        let object = object_path(&root, &id);
        if let Some(blob) = read_object(&object, &id) { return load_hit(vm, blob, &object, path, filename); }
    }

    let input = match source {
        Some(input) => input,
        None => File::open(path).and_then(|file| TsInput::read_open(&file, metadata.as_ref()))
            .map_err(|error| import::os_error(&mut vm.rt, error, path))?,
    };
    let index = index.filter(|_| input.stamp.is_some());
    let id = digest(&[&recipe, &input.bytes]);
    let object = object_path(&root, &id);
    if let Some(blob) = read_object(&object, &id) {
        if let Some(index) = &index && may_write_bytecode(vm) { index.write(&id); }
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
    if write_atomically(&object, &bytes) {
        if let Some(user) = fresh { prune_user_cache(user); }
        if let Some(index) = index { index.write(&id); }
        bump(vm, &CACHE_WRITES);
        if verbose { eprintln!("# created '{}'", object.display()); }
    }
    bytes.truncate(end);
    let blob = Blob::new(bytes).map_err(|error| vm.rt.raise(Exc::SystemError, format_args!("{error}")))?;
    code::load_named_blob(vm, blob, Some(filename))
}
