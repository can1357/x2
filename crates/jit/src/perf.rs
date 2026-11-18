//! Profiler hooks (`--jit-perf`, docs/contracts/jit.md §10.5 "Profiler hooks"): what external
//! profilers need to attribute samples in JIT code.
//!
//! - `--jit-perf` / `--jit-perf=jitdump` writes `/tmp/jit-<pid>.dump` in the jitdump format
//!   (Linux `tools/perf/Documentation/jitdump-specification.txt`): one `JIT_CODE_LOAD` per
//!   trace body, its fast exit blocks and each baseline function (name and code bytes, so the
//!   profiler's assembly view works), each preceded by a `JIT_CODE_DEBUG_INFO` that maps the
//!   code's addresses to the lines of a listing file in `/tmp/x2-jit-<pid>/` (the IR, exits,
//!   bytecode and source lines of [`crate::listing::Listing::render_notes`]), so the source
//!   view shows samples per IR instruction. It also writes samply marker spans to
//!   `/tmp/marker-<pid>.txt` (recordings and flushes). samply finds both files on macOS
//!   (by their names, when they are opened) and Linux (the dump is mapped executable, as
//!   `perf record` needs for `perf inject -j`).
//! - `--jit-perf=map` appends `start size name` lines to `/tmp/perf-<pid>.map` instead
//!   (`perf report` without inject; no code bytes or line tables).
//!
//! Timestamps are the profilers' clocks: `CLOCK_UPTIME_RAW` (mach absolute time) in
//! nanoseconds on macOS, `CLOCK_MONOTONIC` elsewhere. A forked child reopens the files under
//! its own pid at its first write. Write errors are ignored: profiling output never changes
//! what the program does.

use core::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use vm::state::JitPerf;

use crate::listing::Listing;

/// `JIT_CODE_LOAD` record id.
const CODE_LOAD: u32 = 0;
/// `JIT_CODE_DEBUG_INFO` record id.
const DEBUG_INFO: u32 = 2;
/// The jitdump header's `elf_mach` of the host.
const ELF_MACH: u32 = cfg_select! {
    target_arch = "aarch64" => 183,
    _ => 62,
};

/// The open output files of one process.
struct Sink {
    /// The process they belong to.
    pid: u32,
    /// Whether `out` is a jitdump file (else a perf map).
    jitdump: bool,
    /// The jitdump or perf map file.
    out: File,
    /// The samply marker file (jitdump mode).
    markers: Option<File>,
    /// The listing directory (jitdump mode).
    listings: Option<PathBuf>,
    /// The next `code_index` (jitdump) and listing file number.
    index: u64,
}

/// The mode, set once by [`init`].
static MODE: OnceLock<JitPerf> = OnceLock::new();
/// The files, opened lazily for the current process.
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Sets the mode for the process (the first call wins); [`crate::install`] calls it with
/// `VmConfig::jit_perf`.
pub fn init(mode: JitPerf) {
    let _ = MODE.set(mode);
}

/// The mode set by [`init`].
fn mode() -> JitPerf {
    MODE.get().copied().unwrap_or_default()
}

/// Whether the hooks are on: published code needs a [`Listing`] ([`code_loaded`]).
pub fn enabled() -> bool {
    mode() != JitPerf::Off
}

/// Whether marker spans are written ([`span`]).
pub fn wants_markers() -> bool {
    mode() == JitPerf::Jitdump
}

/// The profilers' clock, in nanoseconds.
pub fn now() -> u64 {
    let clock = cfg_select! {
        target_vendor = "apple" => libc::CLOCK_UPTIME_RAW,
        _ => libc::CLOCK_MONOTONIC,
    };
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid out-pointer.
    unsafe { libc::clock_gettime(clock, &raw mut time) };
    (time.tv_sec.cast_unsigned())
        .wrapping_mul(1_000_000_000)
        .wrapping_add(time.tv_nsec.cast_unsigned())
}

/// The calling thread's id as profilers see it.
fn thread_id() -> u32 {
    cfg_select! {
        target_vendor = "apple" => {
            let mut id = 0_u64;
            // SAFETY: `id` is a valid out-pointer; thread 0 is the calling thread.
            unsafe { libc::pthread_threadid_np(0, &raw mut id) };
            id as u32
        }
        target_os = "linux" => {
            // SAFETY: no preconditions.
            unsafe { libc::gettid() }.cast_unsigned()
        }
        _ => std::process::id(),
    }
}

/// Runs `write` with the current process's files, opening them first if needed; nothing when
/// the hooks are off or the files cannot be opened.
fn with_sink(write: impl FnOnce(&mut Sink)) {
    let mode = mode();
    if mode == JitPerf::Off {
        return;
    }
    let pid = std::process::id();
    let mut guard = SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.as_ref().is_none_or(|sink| sink.pid != pid) {
        *guard = open(mode, pid);
    }
    if let Some(sink) = guard.as_mut() {
        write(sink);
    }
}

/// Opens the files of process `pid`.
fn open(mode: JitPerf, pid: u32) -> Option<Sink> {
    if mode == JitPerf::Map {
        let out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(format!("/tmp/perf-{pid}.map"))
            .ok()?;
        return Some(Sink {
            pid,
            jitdump: false,
            out,
            markers: None,
            listings: None,
            index: 0,
        });
    }
    let mut out = File::create(format!("/tmp/jit-{pid}.dump")).ok()?;
    let mut header = Vec::with_capacity(40);
    for word in [0x4a69_5444, 1, 40, ELF_MACH, 0, pid] {
        header.extend_from_slice(&u32::to_ne_bytes(word));
    }
    header.extend_from_slice(&now().to_ne_bytes());
    header.extend_from_slice(&0_u64.to_ne_bytes());
    out.write_all(&header).ok()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        // perf finds the dump through this executable mapping of it; it stays mapped.
        // SAFETY: maps the file's first page read-only; the mapping is never touched.
        unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE,
                out.as_raw_fd(),
                0,
            )
        };
    }
    let listings = PathBuf::from(format!("/tmp/x2-jit-{pid}"));
    let listings = std::fs::create_dir_all(&listings)
        .is_ok()
        .then_some(listings);
    let markers = File::create(format!("/tmp/marker-{pid}.txt")).ok();
    Some(Sink {
        pid,
        jitdump: true,
        out,
        markers,
        listings,
        index: 0,
    })
}

/// Tells the profiler about the published code `code` (its bytes at their final address)
/// and its `listing`: the fast exit blocks and the rest as two symbols.
pub fn code_loaded(listing: &Listing, code: &[u8]) {
    if mode() == JitPerf::Off {
        return;
    }
    let (fast, body) = code.split_at(listing.entry.min(code.len()));
    let regions = [
        (format!("{} fast exits", listing.title), fast, 0),
        (listing.title.clone(), body, listing.entry),
    ];
    with_sink(|sink| {
        let file = sink.listings.as_ref().and_then(|dir| {
            let (text, lines) = listing.render_notes();
            let path = dir.join(format!(
                "{:05}-{}.txt",
                sink.index,
                file_name(&listing.title)
            ));
            std::fs::write(&path, text).ok()?;
            Some((path.to_string_lossy().into_owned(), lines))
        });
        for (name, bytes, start) in regions {
            if bytes.is_empty() {
                continue;
            }
            let lines = file.as_ref().map(|(path, lines)| {
                let end = start + bytes.len();
                // The line in effect at the region's start, then the region's own entries.
                let first = lines.iter().rev().find(|&&(offset, _)| offset <= start);
                // Offsets from the region's own first byte.
                let entries = first
                    .into_iter()
                    .map(|&(_, line)| (0, line))
                    .chain(
                        lines
                            .iter()
                            .filter(|&&(offset, _)| offset > start && offset < end)
                            .map(|&(offset, line)| (offset - start, line)),
                    )
                    .collect::<Vec<_>>();
                (path.as_str(), entries)
            });
            load(sink, &name, bytes, lines);
        }
    });
}

/// Tells the profiler about code without a listing (`bytes` at their final address).
pub fn code_loaded_bare(name: &str, bytes: &[u8]) {
    with_sink(|sink| load(sink, name, bytes, None));
}

/// Writes the records of one code region: its line table (`(offset, line)` pairs into the
/// listing file `path`), then its load; or its perf map line.
fn load(sink: &mut Sink, name: &str, bytes: &[u8], lines: Option<(&str, Vec<(usize, u32)>)>) {
    let addr = bytes.as_ptr().addr() as u64;
    if !sink.jitdump {
        let mut line = String::new();
        let _ = writeln!(line, "{addr:x} {:x} {name}", bytes.len());
        let _ = sink.out.write_all(line.as_bytes());
        return;
    }
    let mut out = Vec::new();
    if let Some((path, entries)) = lines
        && !entries.is_empty()
    {
        let mut body = Vec::new();
        body.extend_from_slice(&addr.to_ne_bytes());
        body.extend_from_slice(&(entries.len() as u64).to_ne_bytes());
        for (offset, line) in entries {
            body.extend_from_slice(&(addr + offset as u64).to_ne_bytes());
            body.extend_from_slice(&line.to_ne_bytes());
            body.extend_from_slice(&0_u32.to_ne_bytes());
            body.extend_from_slice(path.as_bytes());
            body.push(0);
        }
        record(&mut out, DEBUG_INFO, &body);
    }
    let mut body = Vec::with_capacity(48 + name.len() + bytes.len());
    body.extend_from_slice(&sink.pid.to_ne_bytes());
    body.extend_from_slice(&thread_id().to_ne_bytes());
    for word in [addr, addr, bytes.len() as u64, sink.index] {
        body.extend_from_slice(&word.to_ne_bytes());
    }
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(bytes);
    record(&mut out, CODE_LOAD, &body);
    sink.index += 1;
    let _ = sink.out.write_all(&out);
}

/// Appends a jitdump record: its header (`id`, total size, timestamp), then `body`.
fn record(out: &mut Vec<u8>, id: u32, body: &[u8]) {
    let size = u32::try_from(16 + body.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&id.to_ne_bytes());
    out.extend_from_slice(&size.to_ne_bytes());
    out.extend_from_slice(&now().to_ne_bytes());
    out.extend_from_slice(body);
}

/// Writes a samply marker span from `start` ([`now`]) to now.
pub fn span(start: u64, name: &str) {
    let end = now();
    with_sink(|sink| {
        if let Some(markers) = &mut sink.markers {
            let _ = writeln!(markers, "{start} {end} {name}");
        }
    });
}

/// `title` as a file name: letters, digits, `.`, `_` and `-` kept, the rest `_`, at most 80
/// bytes.
fn file_name(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect()
}
