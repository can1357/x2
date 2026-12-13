//! Heap images of the interpreter's start-up state (ADR 0213).
//!
//! A heap image holds everything a start-up built up to a capture point: the heap's live
//! objects ([`gc::HeapImage`]), the object runtime's tables (`objects::runtime`), and the
//! interpreter's (`state/image.rs`). [`capture`] writes one from a running interpreter;
//! [`restore`] builds an interpreter from one instead of running the code that built the
//! state, moving heap references to the new heap's addresses, pointers into the executable
//! by its slide, and rehashing every hashed container under the new process's hash key.
//!
//! What a capture holds is what the start-up built while [`capturing`] was set: installers
//! that depend on the process (the standard streams, signal handlers, `sys.argv`) skip
//! their process-bound part then, and the embedder runs it after a restore, as after a
//! capture (`builtins::install_process_state`).
//!
//! [`roundtrip`] (`X2_HEAP_IMAGE=roundtrip`) captures the running interpreter, restores the
//! image into a second interpreter in this process and compares the two object by object
//! ([`objects::image::compare`]).

pub mod file;

use core::sync::atomic::{AtomicBool, Ordering};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use abi::{ObjKind, Value};
use gc::{HeapImage, ImageReader, ImageRefusal, ImageWriter};
use objects::runtime::RtShared;

use crate::gil;
use crate::state::{Interpreter, StartError, VmConfig, VmThread};

/// A static whose address tells how far the executable moved between the process that
/// captured an image and this one.
static ANCHOR: u8 = 0;

/// What a heap image holds of the start-up: where it was captured.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// The runtime and the builtins (`x2 -S`): captured after `program::configure` and
    /// `builtins::install_with_options`.
    Base,
    /// `Base` and `site`: captured after `program::startup_through_site`, before
    /// `sys.path[0]`.
    Site,
}

impl Profile {
    /// The profile's name, in image file names and reports.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Site => "site",
        }
    }
}

/// A file's identity and change stamp: device, inode, size, modification and change times
/// (nanoseconds); `None` when it cannot be read. A restore compares the stamps of the files
/// the start-up read with those recorded at the capture.
#[cfg(unix)]
pub fn stamp(path: &Path) -> Option<[i128; 5]> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some([
        i128::from(metadata.dev()),
        i128::from(metadata.ino()),
        i128::from(metadata.size()),
        i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
        i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
    ])
}

/// A file's size and modification time (the stamp where no inode exists).
#[cfg(not(unix))]
pub fn stamp(path: &Path) -> Option<[i128; 5]> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some([
        0,
        0,
        i128::from(metadata.len()),
        i128::try_from(modified.as_nanos()).ok()?,
        0,
    ])
}

/// The bytes of a path, for an image header.
fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        std::borrow::Cow::Borrowed(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
    }
    #[cfg(not(unix))]
    {
        std::borrow::Cow::Owned(path.to_string_lossy().into_owned().into_bytes())
    }
}

/// The path of [`path_bytes`]' bytes.
fn bytes_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Set while a start-up is built for a capture ([`capturing`]).
static CAPTURING: AtomicBool = AtomicBool::new(false);

/// The magic bytes an image file starts with.
const MAGIC: &[u8; 8] = b"X2HEAPIM";

/// The image file's layout version; bump on any change of any layer's encoding.
const FILE_FORMAT: u32 = 2;

/// Whether the start-up being built is for a capture: process-bound installers skip their
/// process-bound part (the embedder runs it after the capture, as after a restore).
pub fn capturing() -> bool {
    CAPTURING.load(Ordering::Relaxed)
}

/// Starts or ends building a start-up for a capture ([`capturing`]).
pub fn set_capturing(on: bool) {
    CAPTURING.store(on, Ordering::Relaxed);
}

/// The address of [`ANCHOR`] in this process.
fn anchor() -> usize {
    (&raw const ANCHOR).addr()
}

/// A checksum of `bytes`: four multiply-rotate lanes over little-endian words, so a corrupt
/// image is rejected before anything is restored from it, at a few bytes per cycle.
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut lanes = [1_u64, 2, 3, 4];
    let (blocks, rest) = bytes.as_chunks::<32>();
    for block in blocks {
        for (lane, word) in lanes.iter_mut().zip(block.as_chunks::<8>().0) {
            *lane = (*lane ^ u64::from_le_bytes(*word))
                .wrapping_mul(K)
                .rotate_left(29);
        }
    }
    let mut tail =
        lanes[0] ^ lanes[1].rotate_left(17) ^ lanes[2].rotate_left(31) ^ lanes[3].rotate_left(47);
    for &byte in rest {
        tail = (tail ^ u64::from(byte)).wrapping_mul(K).rotate_left(29);
    }
    (tail ^ bytes.len() as u64).wrapping_mul(K)
}

/// Captures the running interpreter (`vm`, its main thread at a capture point: no Python
/// frame live, nothing pending, the process-bound state detached) into image file bytes
/// under `key`, the description of the start-up the image stands for, and with the current
/// stamps of `probes`, the files the start-up read beyond those the key names: a restore
/// must present the same key and find the same stamps.
///
/// Clears binding protocol caches, puts code objects in the state an image holds and runs a
/// full collection first; the image holds the survivors.
///
/// # Errors
/// What keeps the state out of an image ([`ImageRefusal`]).
pub fn capture(vm: &mut VmThread, key: &str, probes: &[PathBuf]) -> Result<Vec<u8>, ImageRefusal> {
    let executable = pal::executable::current()
        .ok_or_else(|| ImageRefusal::new("the executable cannot be read", 0))?;
    if vm.rt.is_pending() {
        return Err(ImageRefusal::new("an exception is pending", 0));
    }
    crate::binding::protocol::clear_caches_for_image(vm);
    crate::code::image::prepare(vm)?;
    vm.rt.heap_mut().collect();
    let mut tables = ImageWriter::new();
    let heap = objects::image::capture(&mut vm.rt, executable.span.clone(), &mut tables)?;
    vm.shared.get().image_save(&mut tables, &executable.span)?;
    crate::code::image::save(&vm.rt, &mut tables)?;
    let mut payload = ImageWriter::new();
    heap.encode(&mut payload);
    payload.raw(&tables.finish());
    let payload = payload.finish();
    let mut out = ImageWriter::new();
    out.raw(MAGIC);
    out.u32(FILE_FORMAT);
    out.bytes(&executable.build_id);
    out.text(key);
    out.usize(probes.len());
    for probe in probes {
        out.bytes(&path_bytes(probe));
        match stamp(probe) {
            None => out.u8(0),
            Some(stamp) => {
                out.u8(1);
                for part in stamp {
                    out.u64(part as u64);
                    out.u64((part >> 64) as u64);
                }
            }
        }
    }
    out.usize(anchor());
    out.u64(checksum(&payload));
    out.bytes(&payload);
    Ok(out.finish())
}

/// The payload of image file `bytes` when its header matches this executable, `key` and
/// the stamps of its probed files, with the executable's slide; why not otherwise
/// ([`StartError::ImageStale`] for an image of another build, another start-up or changed
/// files, [`StartError::Image`] for a corrupt one).
fn payload<'a>(bytes: &'a [u8], key: &str) -> Result<(&'a [u8], usize), StartError> {
    let corrupt = |reason: &str| StartError::Image(reason.to_owned());
    let stale = |reason: String| StartError::ImageStale(reason);
    let mut input = ImageReader::new(bytes);
    let magic = input.raw(MAGIC.len());
    if magic != Some(MAGIC.as_slice()) || input.u32() != Some(FILE_FORMAT) {
        return Err(stale("not a heap image of this format".to_owned()));
    }
    let build = input.slice().ok_or_else(|| corrupt("a truncated header"))?;
    let executable =
        pal::executable::current().ok_or_else(|| corrupt("the executable cannot be read"))?;
    if build != executable.build_id.as_slice() {
        return Err(stale("written by another build".to_owned()));
    }
    if input.text() != Some(key) {
        return Err(stale("written for another start-up".to_owned()));
    }
    let probes = input.usize().ok_or_else(|| corrupt("a truncated header"))?;
    for _ in 0..probes {
        let path = bytes_path(input.slice().ok_or_else(|| corrupt("a truncated header"))?);
        let recorded = match input.u8() {
            Some(0) => None,
            Some(1) => {
                let mut stamp = [0_i128; 5];
                for part in &mut stamp {
                    let low = input.u64().ok_or_else(|| corrupt("a truncated header"))?;
                    let high = input.u64().ok_or_else(|| corrupt("a truncated header"))?;
                    *part = (i128::from(high as i64) << 64) | i128::from(low);
                }
                Some(stamp)
            }
            _ => return Err(corrupt("a malformed header")),
        };
        if stamp(&path) != recorded {
            return Err(stale(format!("{} changed", path.display())));
        }
    }
    let anchor_then = input.usize().ok_or_else(|| corrupt("a truncated header"))?;
    let sum = input.u64().ok_or_else(|| corrupt("a truncated header"))?;
    let payload = input.slice().ok_or_else(|| corrupt("a truncated image"))?;
    if input.remaining() != 0 || checksum(payload) != sum {
        return Err(corrupt("a corrupt image"));
    }
    Ok((payload, anchor().wrapping_sub(anchor_then)))
}

/// Builds an interpreter from image file `bytes` written under `key` (see [`capture`]):
/// its heap, runtime and interpreter tables, the hashed containers rehashed under this
/// process's hash key (`config.hash_seed`). The calling OS thread becomes its main thread,
/// with its GIL held, as after [`Interpreter::new`].
///
/// # Errors
/// [`StartError::ImageStale`] for an image of another build or start-up or whose probed
/// files changed, [`StartError::Image`] for a corrupt or unfitting one (nothing of the process is
/// changed then, except that a heap may have been reserved and freed again), and the
/// assembly errors of [`Interpreter::new`].
pub fn restore(config: VmConfig, bytes: &[u8], key: &str) -> Result<Box<Interpreter>, StartError> {
    let (payload, slide) = payload(bytes, key)?;
    let mut input = ImageReader::new(payload);
    let heap = HeapImage::decode(&mut input)
        .ok_or_else(|| StartError::Image("a malformed heap".to_owned()))?;
    let (rt, relocation, pending) = RtShared::image_restore(
        Interpreter::rt_config(&config),
        Interpreter::hooks(),
        &heap,
        slide,
        &mut input,
    )
    .map_err(StartError::Image)?;
    drop(heap);
    let mut interpreter = Interpreter::assemble(config, rt)?;
    interpreter
        .image_load(&mut input, &relocation)
        .map_err(StartError::Image)?;
    let vm = interpreter.main_context_mut();
    crate::code::image::load(&mut vm.rt, &mut input, &relocation).map_err(StartError::Image)?;
    if input.remaining() != 0 {
        return Err(StartError::Image(
            "trailing bytes after the tables".to_owned(),
        ));
    }
    let rehashed = vm.rt.finish_restore(pending);
    if rehashed.is_err() {
        let exception = vm.rt.take_exception();
        let name = vm.rt.type_of(exception).display_name().to_string();
        return Err(StartError::Image(format!("rehashing raised {name}")));
    }
    if config.gc_verify
        && let Err(error) = vm.rt.heap().verify()
    {
        return Err(StartError::Image(format!(
            "the restored heap fails verification: {error}"
        )));
    }
    Ok(interpreter)
}

/// What [`roundtrip`] hands the thread that restores the second interpreter.
struct Original {
    bytes: Vec<u8>,
    key: String,
    config: VmConfig,
    /// The captured interpreter and its main thread's runtime, read while its GIL is released
    /// (no other thread runs it at a capture point).
    interpreter: *const Interpreter,
    rt: *const objects::Rt,
}

// SAFETY: the pointers are read only by the thread that holds them, while the interpreter
// they name stays alive and idle in `roundtrip`'s caller.
unsafe impl Send for Original {}

/// Captures `vm`'s interpreter, restores the image into a second interpreter on this OS
/// thread (while `vm`'s GIL is released, as `_interpreters.create` makes a child) and
/// compares the two object by object from their paired roots; returns the number of objects
/// paired. The second interpreter is dropped; `vm` continues unchanged (but collected).
///
/// # Errors
/// The capture's refusal, the restore's error or the first difference.
pub fn roundtrip(vm: &mut VmThread) -> Result<usize, String> {
    let bytes = capture(vm, "roundtrip", &[]).map_err(|refusal| refusal.to_string())?;
    verify(vm, bytes, "roundtrip")
}

/// Restores image file `bytes`, written under `key`, into a second interpreter on this OS
/// thread (while `vm`'s GIL is released, as `_interpreters.create` makes a child) and
/// compares it with `vm`'s, built cold as for a capture, object by object from their paired
/// roots (`X2_HEAP_IMAGE=verify`); returns the number of objects paired. The second
/// interpreter is dropped; `vm` continues with its code objects in the state an image holds
/// (`code::image::prepare`), and its process-bound state detached as its caller left it.
///
/// # Errors
/// The restore's error or the first difference.
pub fn verify(vm: &mut VmThread, bytes: Vec<u8>, key: &str) -> Result<usize, String> {
    crate::binding::protocol::clear_caches_for_image(vm);
    crate::code::image::prepare(vm).map_err(|refusal| refusal.to_string())?;
    let original = Original {
        bytes,
        key: key.to_owned(),
        config: *vm.config(),
        interpreter: core::ptr::from_ref(vm.shared.get()),
        rt: &raw const vm.rt,
    };
    vm.allow_threads(move || {
        let original = original;
        let previous = gil::current_thread_state();
        let result = match restore(original.config, &original.bytes, &original.key) {
            Ok(mut copy) => {
                let gil = Arc::clone(copy.gil());
                let main = copy.threads().main();
                let context = copy.main_context_mut();
                // SAFETY: see `Original`.
                let (interpreter, rt) = unsafe { (&*original.interpreter, &*original.rt) };
                let left = interpreter.image_roots(rt);
                let right = context.shared.get().image_roots(&context.rt);
                let result = if left.len() == right.len() {
                    let roots: Vec<(String, Value, Value)> = left
                        .into_iter()
                        .zip(right)
                        .map(|((name, x), (_, y))| (name, x, y))
                        .collect();
                    objects::image::compare(rt, &mut context.rt, &roots, &|kind, x, y| {
                        if kind == ObjKind::Code {
                            crate::code::image::compare(x, y)
                        } else {
                            Ok(())
                        }
                    })
                } else {
                    Err(format!("{} roots against {}", left.len(), right.len()))
                };
                drop(copy);
                gil.release(main, false);
                result
            }
            Err(error) => Err(error.to_string()),
        };
        gil::set_current_thread_state(previous);
        result
    })
}
