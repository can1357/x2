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
//! - `--jit-perf=vtune` (the default when [`VTUNE_COLLECTOR`] is set, as VTune sets it in the
//!   processes it launches) reports the same regions to Intel VTune through its JIT profiling
//!   API: the collector library that variable names, loaded as Intel's `jitprofiling.c` loads
//!   it, receives one `iJVM_EVENT_TYPE_METHOD_LOAD_FINISHED_V2` per region (module `x2-jit`,
//!   the region's title, and a line table into the same listing files).
//!
//! Timestamps are the profilers' clocks: `CLOCK_UPTIME_RAW` (mach absolute time) in
//! nanoseconds on macOS, `CLOCK_MONOTONIC` elsewhere. A forked child reopens the files (and
//! the collector) under its own pid at its first write. Write errors are ignored: profiling
//! output never changes what the program does.

use core::ffi::{c_char, c_void};
use core::fmt::Write as _;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use vm::state::{JitPerf, VTUNE_COLLECTOR};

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

/// Where one process's descriptions go.
enum Out {
    /// `/tmp/jit-<pid>.dump` and the samply marker file `/tmp/marker-<pid>.txt`.
    Jitdump { dump: File, markers: Option<File> },
    /// `/tmp/perf-<pid>.map`.
    Map(File),
    /// The VTune collector.
    Vtune(Collector),
}

/// The open outputs of one process.
struct Sink {
    /// The process they belong to.
    pid: u32,
    /// Where the descriptions go.
    out: Out,
    /// The listing directory (jitdump and vtune modes).
    listings: Option<PathBuf>,
    /// The next region number: jitdump `code_index`, VTune method id less one, listing file
    /// number.
    index: u64,
}

/// The mode, set once by [`init`].
static MODE: OnceLock<JitPerf> = OnceLock::new();
/// The outputs, opened lazily for the current process.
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
    pal::clock::perf_counter_ns().cast_unsigned()
}

/// The calling thread's id as profilers see it.
fn thread_id() -> u32 {
    vm::threads::current_native_id() as u32
}

/// Runs `write` with the current process's outputs, opening them first if needed; nothing
/// when the hooks are off or the outputs cannot be opened.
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

/// Opens the outputs of process `pid`.
fn open(mode: JitPerf, pid: u32) -> Option<Sink> {
    let out = match mode {
        JitPerf::Off => return None,
        JitPerf::Map => Out::Map(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(format!("/tmp/perf-{pid}.map"))
                .ok()?,
        ),
        JitPerf::Jitdump => Out::Jitdump {
            dump: open_dump(pid)?,
            markers: File::create(format!("/tmp/marker-{pid}.txt")).ok(),
        },
        JitPerf::Vtune => Out::Vtune(Collector::open()?),
    };
    let listings = (mode != JitPerf::Map)
        .then(|| PathBuf::from(format!("/tmp/x2-jit-{pid}")))
        .filter(|dir| std::fs::create_dir_all(dir).is_ok());
    Some(Sink {
        pid,
        out,
        listings,
        index: 0,
    })
}

/// Creates `/tmp/jit-<pid>.dump` with its header.
fn open_dump(pid: u32) -> Option<File> {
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
    Some(out)
}

/// Publishes one contiguous region (trace body, detached restore block or baseline code).
pub fn code_loaded(listing: &Listing, code: &[u8]) {
    if mode() == JitPerf::Off || code.is_empty() {
        return;
    }
    with_sink(|sink| {
        let file = sink.listings.as_ref().and_then(|dir| {
            let (text, mut lines) = listing.render_notes();
            lines.retain(|&(offset, _)| offset < code.len());
            let path = dir.join(format!(
                "{:05}-{}.txt",
                sink.index,
                file_name(&listing.title)
            ));
            std::fs::write(&path, text).ok()?;
            Some((path.to_string_lossy().into_owned(), lines))
        });
        match file {
            Some((path, lines)) => load(sink, &listing.title, code, Some((&path, lines))),
            None => load(sink, &listing.title, code, None),
        }
    });
}

/// Tells the profiler about code without a listing (`bytes` at their final address).
pub fn code_loaded_bare(name: &str, bytes: &[u8]) {
    with_sink(|sink| load(sink, name, bytes, None));
}

/// Describes one code region: its line table (`(offset, line)` pairs into the listing file
/// `path`, ascending: the code from each offset on belongs to its line), then its load.
fn load(sink: &mut Sink, name: &str, bytes: &[u8], lines: Option<(&str, Vec<(usize, u32)>)>) {
    match &mut sink.out {
        Out::Map(out) => {
            let mut line = String::new();
            let _ = writeln!(line, "{:x} {:x} {name}", bytes.as_ptr().addr(), bytes.len());
            let _ = out.write_all(line.as_bytes());
        }
        Out::Jitdump { dump, .. } => {
            let _ = dump.write_all(&jitdump_load(sink.pid, sink.index, name, bytes, lines));
        }
        Out::Vtune(collector) => collector.load(sink.index, name, bytes, lines),
    }
    sink.index += 1;
}

/// The jitdump records of one code region: its `JIT_CODE_DEBUG_INFO` when it has lines, then
/// its `JIT_CODE_LOAD` numbered `index`.
fn jitdump_load(
    pid: u32,
    index: u64,
    name: &str,
    bytes: &[u8],
    lines: Option<(&str, Vec<(usize, u32)>)>,
) -> Vec<u8> {
    let addr = bytes.as_ptr().addr() as u64;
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
    body.extend_from_slice(&pid.to_ne_bytes());
    body.extend_from_slice(&thread_id().to_ne_bytes());
    for word in [addr, addr, bytes.len() as u64, index] {
        body.extend_from_slice(&word.to_ne_bytes());
    }
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(bytes);
    record(&mut out, CODE_LOAD, &body);
    out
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
        if let Out::Jitdump {
            markers: Some(markers),
            ..
        } = &mut sink.out
        {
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

/// `iJVM_EVENT_TYPE_METHOD_LOAD_FINISHED_V2` (ittapi `jitprofiling.h`).
const METHOD_LOAD_FINISHED_V2: u32 = 21;
/// `iJIT_SAMPLING_ON`: the collector's `Initialize` result when it takes notifications.
const SAMPLING_ON: u32 = 1;
/// The module VTune groups x2's regions under.
const MODULE: &core::ffi::CStr = c"x2-jit";

/// ittapi's `iJIT_Method_Load_V2`: one code region.
#[repr(C)]
struct MethodLoad {
    /// `method_id`: unique per region, never 0.
    id: u32,
    name: *const c_char,
    address: *const u8,
    size: u32,
    /// `line_number_size`.
    line_count: u32,
    /// `line_number_table`.
    lines: *const LineNumberInfo,
    class_file: *const c_char,
    source_file: *const c_char,
    module: *const c_char,
}

/// ittapi's `LineNumberInfo`: the code from the previous entry's `offset` (0 for the first)
/// up to this `offset` belongs to `line`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct LineNumberInfo {
    offset: u32,
    line: u32,
}

/// The VTune collector's `NotifyEvent(event, data)`.
type Notify = unsafe extern "C" fn(u32, *mut c_void) -> u32;
/// The VTune collector's `Initialize()`.
type Initialize = unsafe extern "C" fn() -> u32;

/// VTune's JIT profiling collector, loaded from the library [`VTUNE_COLLECTOR`] names.
struct Collector {
    notify: Notify,
}

impl Collector {
    /// Loads the collector and initializes it, as ittapi's `jitprofiling.c` does; `None`
    /// without the variable, when the library or its `NotifyEvent`/`Initialize` is missing,
    /// or when it reports that no collection runs. The library is never unloaded.
    fn open() -> Option<Self> {
        let path = CString::new(std::env::var(VTUNE_COLLECTOR).ok()?).ok()?;
        // SAFETY: loads the collector library VTune named for this process, running its
        // initializers, which is what `jitprofiling.c` does.
        let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
        if library.is_null() {
            return None;
        }
        // SAFETY: symbol lookups in a handle that stays open.
        let (notify, initialize) = unsafe {
            (
                libc::dlsym(library, c"NotifyEvent".as_ptr()),
                libc::dlsym(library, c"Initialize".as_ptr()),
            )
        };
        if notify.is_null() || initialize.is_null() {
            return None;
        }
        // SAFETY: the collector exports `unsigned NotifyEvent(unsigned, void *)` and
        // `unsigned Initialize(void)` (ittapi `jitprofiling.c`), and stays loaded.
        let (notify, initialize) = unsafe {
            (
                core::mem::transmute::<*mut c_void, Notify>(notify),
                core::mem::transmute::<*mut c_void, Initialize>(initialize),
            )
        };
        // SAFETY: called once per load, before any notification, as `jitprofiling.c` does.
        (unsafe { initialize() } == SAMPLING_ON).then_some(Self { notify })
    }

    /// Reports region number `index` (`bytes` at their final address) under `name`, with its
    /// line table into the listing file `path` when it has one.
    fn load(&self, index: u64, name: &str, bytes: &[u8], lines: Option<(&str, Vec<(usize, u32)>)>) {
        let (Ok(id), Ok(size), Ok(name)) = (
            u32::try_from(index + 1),
            u32::try_from(bytes.len()),
            CString::new(name),
        ) else {
            return;
        };
        let (path, table) = match lines {
            Some((path, lines)) => (CString::new(path).ok(), vtune_lines(&lines, bytes.len())),
            None => (None, Vec::new()),
        };
        let mut region = MethodLoad {
            id,
            name: name.as_ptr(),
            address: bytes.as_ptr(),
            size,
            line_count: u32::try_from(table.len()).unwrap_or(0),
            lines: if table.is_empty() {
                core::ptr::null()
            } else {
                table.as_ptr()
            },
            class_file: core::ptr::null(),
            source_file: path
                .as_ref()
                .map_or(core::ptr::null(), |path| path.as_ptr()),
            module: MODULE.as_ptr(),
        };
        // SAFETY: `region` and the strings and table it points to outlive the call, which
        // copies what it keeps; `bytes` is the committed code.
        unsafe { (self.notify)(METHOD_LOAD_FINISHED_V2, (&raw mut region).cast()) };
    }
}

/// `lines` (ascending `(offset, line)`: the code from `offset` on belongs to `line`) as
/// VTune's table for `len` bytes of code, whose entries end their ranges instead.
fn vtune_lines(lines: &[(usize, u32)], len: usize) -> Vec<LineNumberInfo> {
    let ends = lines.iter().skip(1).map(|&(offset, _)| offset).chain([len]);
    lines
        .iter()
        .zip(ends)
        .map(|(&(_, line), end)| LineNumberInfo {
            offset: u32::try_from(end).unwrap_or(u32::MAX),
            line,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{LineNumberInfo, vtune_lines};

    #[test]
    fn vtune_entries_end_their_ranges() {
        let info = |offset, line| LineNumberInfo { offset, line };
        assert_eq!(
            vtune_lines(&[(0, 2), (4, 7), (10, 3)], 16),
            [info(4, 2), info(10, 7), info(16, 3)]
        );
        assert_eq!(vtune_lines(&[(8, 5)], 12), [info(12, 5)]);
        assert!(vtune_lines(&[], 12).is_empty());
    }
}
