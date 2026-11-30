//! Host-native `Bun.build({compile})` images. ELF permits an overlay; on Darwin the
//! payload extends the final Mach-O string table (after all referenced symbol names),
//! so codesign covers both program and assets. No JS compiler, shell or auxiliary
//! executable is started at application launch.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(target_os = "linux")]
mod elf;
#[cfg(target_os = "macos")]
mod macho;

const MAGIC: &[u8; 16] = b"X2:STANDALONE:01";
const TRAILER: u64 = 24;
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Image {
    flags: String,
    metadata: String,
    assets: Vec<(u64, u64)>,
    file: File,
    library: PathBuf,
    temporary: bool,
}
static IMAGE: OnceLock<Image> = OnceLock::new();
// Only the command-line host installs the startup dispatcher ([`load`]). Embedders and
// Rust test binaries using the VM must never be copied as an executable template.
static HOST: AtomicBool = AtomicBool::new(false);

/// The running executable to copy into a standalone image: only in the command-line host.
fn template() -> io::Result<PathBuf> {
    if !HOST.load(Ordering::Acquire) {
        return Err(invalid("standalone compilation requires the x2 command-line runtime"));
    }
    #[cfg(target_os = "linux")]
    return Ok(PathBuf::from("/proc/self/exe"));
    #[cfg(target_os = "macos")]
    return std::env::current_exe();
}

fn invalid(message: &'static str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message) }
fn read_u64(file: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    file.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}
fn field(file: &mut File, limit: u64) -> io::Result<(u64, u64)> {
    let length = read_u64(file)?;
    let start = file.stream_position()?;
    if start > limit || length > limit - start { return Err(invalid("invalid standalone field length")); }
    Ok((start, length))
}
fn read_text(file: &mut File, limit: u64) -> io::Result<String> {
    let (_, length) = field(file, limit)?;
    let mut text = String::new();
    file.take(length).read_to_string(&mut text)?;
    Ok(text)
}
fn trailer(file: &mut File, end: u64) -> io::Result<Option<u64>> {
    if end < TRAILER { return Ok(None); }
    file.seek(SeekFrom::Start(end - TRAILER))?;
    let start = read_u64(file)?;
    let mut magic = [0; 16];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC { return Ok(None); }
    if start >= end - TRAILER { return Err(invalid("invalid standalone image offset")); }
    Ok(Some(start))
}

/// Load a compiled image, before interpreting a single command-line option.
/// # Errors
/// An identified image was malformed or its library could not be initialized.
pub fn load() -> io::Result<Option<(String, String)>> {
    HOST.store(true, Ordering::Release);
    // A plain runtime is told apart from its mapped image, without opening its file.
    #[cfg(target_os = "macos")]
    if macho::mapped_payload() == Some(false) {
        return Ok(None);
    }
    #[cfg(target_os = "linux")]
    if !elf::marked() {
        return Ok(None);
    }
    let exe = template()?;
    let mut file = File::open(&exe)?;
    #[cfg(target_os = "macos")]
    let end = match macho::layout(&mut file)? { Some(image) => image.str_end(), None => return Ok(None) };
    #[cfg(not(target_os = "macos"))]
    let end = file.metadata()?.len();
    let Some(start) = trailer(&mut file, end)? else { return Ok(None); };
    let limit = end - TRAILER;
    file.seek(SeekFrom::Start(start))?;
    let name = read_text(&mut file, limit)?;
    let flags = read_text(&mut file, limit)?;
    let metadata = read_text(&mut file, limit)?;
    let source_at = file.stream_position()? + 8;
    let source = read_text(&mut file, limit)?;
    let count = read_u64(&mut file)?;
    let remaining = limit.checked_sub(file.stream_position()?).ok_or_else(|| invalid("truncated standalone index"))?;
    if count > remaining / 8 { return Err(invalid("invalid standalone asset count")); }
    let mut assets = Vec::with_capacity(1 + count as usize);
    assets.push((source_at, source.len() as u64));
    for _ in 0..count {
        let (at, length) = field(&mut file, limit)?;
        assets.push((at, length));
        file.seek(SeekFrom::Start(at + length))?;
    }
    let (library, temporary) = library_files()?;
    IMAGE.set(Image { flags, metadata, assets, file, library, temporary }).map_err(|_| invalid("standalone already loaded"))?;
    Ok(Some((name, source)))
}

pub(crate) fn library() -> Option<&'static Path> { Some(&IMAGE.get()?.library) }
pub(crate) fn metadata() -> Option<&'static str> { Some(&IMAGE.get()?.metadata) }
pub(crate) fn flags() -> &'static str {
    &IMAGE.get().expect("flags requested after loading a standalone").flags
}
pub(crate) fn cleanup() {
    if let Some(image) = IMAGE.get() && image.temporary { let _ = fs::remove_dir_all(&image.library); }
}
pub(crate) fn asset(index: usize, offset: u64, length: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let image = IMAGE.get().ok_or_else(|| invalid("not a standalone executable"))?;
    let &(at, size) = image.assets.get(index).ok_or_else(|| invalid("unknown embedded asset"))?;
    if offset > size || length > size - offset { return Err(invalid("invalid embedded asset range")); }
    let mut bytes = vec![0; usize::try_from(length).map_err(|_| invalid("asset too large"))?];
    image.file.read_exact_at(&mut bytes, at + offset)?;
    Ok(bytes)
}

fn temporary(parent: &Path) -> PathBuf {
    parent.join(format!(".x2-compile-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Materialize the pinned pure-Python library (used by the JS builtin modules) once
/// per user and library digest. Without a writable cache, use a private temp directory.
fn library_files() -> io::Result<(PathBuf, bool)> {
    use std::os::unix::fs::DirBuilderExt;
    let cache = crate::source::user_cache_root().and_then(|p| p.parent().map(|parent| parent.join("standalone")));
    let cache = cache.filter(|dir| fs::create_dir_all(dir).is_ok());
    let directory = cache.as_ref().map(|p| p.join(env!("X2_STANDALONE_LIB_ID")));
    if let Some(dir) = &directory && dir.is_dir() { return Ok((dir.clone(), false)); }
    let private_dir = |parent: &Path| -> io::Result<PathBuf> {
        loop {
            let dir = temporary(parent);
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    };
    let temp = cache.as_deref().and_then(|dir| private_dir(dir).ok());
    let destination = temp.as_ref().and(directory);
    let temp = match temp { Some(path) => path, None => private_dir(&std::env::temp_dir())? };
    let result = unpack_library(&temp).and_then(|()| {
        if let Some(dir) = destination {
            if let Err(e) = fs::rename(&temp, &dir) && !dir.is_dir() { return Err(e); }
            Ok((dir, false))
        } else { Ok((temp.clone(), true)) }
    });
    if !matches!(result, Ok((_, true))) { let _ = fs::remove_dir_all(&temp); }
    result
}

fn unpack_library(root: &Path) -> io::Result<()> {
    #[link(name = "z")]
    unsafe extern "C" { fn uncompress(out: *mut u8, size: &mut libc::c_ulong, src: *const u8, length: libc::c_ulong) -> libc::c_int; }
    let packed = include_bytes!(concat!(env!("OUT_DIR"), "/standalone-stdlib.z"));
    let mut size = env!("X2_STANDALONE_LIB_SIZE").parse::<libc::c_ulong>().expect("build-time library size");
    let mut unpacked = vec![0; size as usize];
    // SAFETY: both arrays remain live, with exactly the capacities passed to zlib.
    if unsafe { uncompress(unpacked.as_mut_ptr(), &mut size, packed.as_ptr(), packed.len() as _) } != 0 || size as usize != unpacked.len() {
        return Err(invalid("invalid embedded standard library"));
    }
    // The catalog is produced by standalone_stdlib.py and compiled into the runtime.
    let mut bytes = unpacked.as_slice();
    while !bytes.is_empty() {
        let (head, tail) = bytes.split_first_chunk::<8>().expect("embedded file header");
        let (path, tail) = tail.split_at(u32::from_le_bytes(head[..4].try_into().unwrap()) as usize);
        let (contents, tail) = tail.split_at(u32::from_le_bytes(head[4..].try_into().unwrap()) as usize);
        let path = root.join(std::str::from_utf8(path).expect("UTF-8 library name"));
        fs::create_dir_all(path.parent().expect("library directory"))?;
        fs::write(path, contents)?;
        bytes = tail;
    }
    Ok(())
}

/// Build under a private name in the output directory. No partial or non-executable
/// intermediate file replaces an existing output if writing or signing fails.
pub(crate) fn write(path: &Path, emit: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let exe = &template()?;
    let template = fs::metadata(exe)?;
    if let Ok(old) = fs::metadata(path) && old.dev() == template.dev() && old.ino() == template.ino() {
        return Err(invalid("cannot overwrite running executable"));
    }
    let parent = path.parent().ok_or_else(|| invalid("no output directory"))?;
    fs::create_dir_all(parent)?;
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let mut template_name = CString::new(parent.join(".x2-compile-XXXXXX").as_os_str().as_bytes())?.into_bytes_with_nul();
    // SAFETY: mkdtemp replaces only the six trailing Xs in this writable C string.
    if unsafe { libc::mkdtemp(template_name.as_mut_ptr().cast()) }.is_null() { return Err(io::Error::last_os_error()); }
    let staging = Path::new(OsStr::from_bytes(&template_name[..template_name.len() - 1]));
    let temp = staging.join("image");
    let result = (|| {
        let mut file = OpenOptions::new().create_new(true).read(true).write(true).mode(0o755).open(&temp)?;
        io::copy(&mut File::open(exe)?, &mut file)?;
        #[cfg(target_os = "macos")]
        let mut file = {
            // codesign replaces its target inode. Reopen only inside our private staging directory.
            drop(file);
            macho::remove_signature(&temp)?;
            OpenOptions::new().read(true).write(true).open(&temp)?
        };
        #[cfg(target_os = "macos")]
        let layout = macho::layout(&mut file)?.ok_or_else(|| invalid("standalone compilation requires a thin native Mach-O runtime"))?;
        #[cfg(target_os = "macos")]
        let end = layout.str_end();
        #[cfg(target_os = "linux")]
        let end = file.metadata()?.len();
        #[cfg(target_os = "linux")]
        {
            // The image tells itself apart from the plain runtime by this byte (`elf::marked`).
            file.seek(SeekFrom::Start(elf::mark_offset()?))?;
            file.write_all(&[elf::IMAGE])?;
        }
        let start = trailer(&mut file, end)?.unwrap_or(end);
        file.seek(SeekFrom::Start(start))?;
        emit(&mut file)?;
        // Keep the string table 16-byte aligned through signing.
        let padding = (16 - (file.stream_position()? + TRAILER) % 16) % 16;
        file.write_all(&[0; 16][..padding as usize])?;
        file.write_all(&start.to_le_bytes())?;
        file.write_all(MAGIC)?;
        let end = file.stream_position()?;
        file.set_len(end)?;
        #[cfg(target_os = "macos")]
        layout.extend(&mut file, end)?;
        drop(file);
        #[cfg(target_os = "macos")]
        macho::sign(&temp)?;
        fs::rename(&temp, path)
    })();
    let _ = fs::remove_dir_all(staging);
    result
}
