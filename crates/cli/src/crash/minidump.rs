//! Writes the crash as a minidump (`x2-crash-<pid>.dmp`): every thread's registers and stack,
//! the loaded images with their build ids, memory around the crashing thread's registers and the
//! ranges the crash handler adds (JIT code, VM value stacks). `minidump-stackwalk` and lldb read it
//! and symbolize native frames from the images' own symbols.
//!
//! The format is Microsoft's minidump with Breakpad's extensions, as Breakpad and Crashpad write it
//! on macOS and Linux: Mach exceptions and the Microsoft `CONTEXT_ARM64` layout on macOS, the
//! signal as the exception code and `/proc/self/maps` on Linux.
//!
//! [`write`] runs inside the fatal-signal handler while other threads keep running: it stops them
//! for the duration of the dump (`thread_suspend` on macOS; on Linux a real-time signal whose
//! handler records the thread's registers and waits), reads every byte of memory through
//! [`memory::read`], allocates nothing (its tables are static) and streams memory to the file
//! through a fixed buffer.

use core::cell::UnsafeCell;
use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, Ordering};

use super::context::GPRS;
use super::{Fault, Registers, images, memory};

/// What to put in a minidump besides the threads and images [`write`] finds itself.
pub struct Dump<'a> {
    /// The signal that ended the process.
    pub fault: &'a Fault,
    /// The crashing thread's registers when the signal arrived.
    pub registers: &'a Registers,
    /// Extra `(start, len)` ranges to include (JIT code, VM value stacks); unreadable pages in
    /// them are left out.
    pub memory: &'a [(u64, u64)],
}

/// Writes a minidump of this process to `fd`, which must be a regular file positioned at offset
/// 0 (the header and stream directory are patched in with `pwrite` once everything else is
/// written). Returns the dump's size in bytes.
///
/// # Errors
/// The errno of a failed `write` or `pwrite` to `fd`; `EBUSY` while another thread is writing a
/// dump; `EFBIG` when the dump would pass the format's 4 GiB limit.
pub fn write(fd: c_int, dump: &Dump<'_>) -> Result<u64, i32> {
    if WORK.busy.swap(true, Ordering::Acquire) {
        return Err(libc::EBUSY);
    }
    // SAFETY: `busy` gives this call exclusive use of the workspace.
    let work = unsafe { &mut *WORK.cell.get() };
    work.thread_count = 0;
    threads::pause(dump, work);
    let result = emit(fd, dump, work);
    threads::resume(work);
    WORK.busy.store(false, Ordering::Release);
    result
}

/// Lets the threads a [`write`] stopped run again after a fault abandoned that `write` midway
/// (it resumes them itself when it returns), and readies the writer for another dump.
///
/// # Safety
/// No [`write`] may be running: call it on the thread whose `write` was abandoned.
pub unsafe fn release() {
    // SAFETY: caller contract: the `write` that held the workspace is gone.
    let work = unsafe { &mut *WORK.cell.get() };
    threads::resume(work);
    WORK.busy.store(false, Ordering::Release);
}

/// The most threads recorded; the rest are left out.
const MAX_THREADS: usize = 1024;
/// The most memory ranges recorded (after splitting at unreadable pages, before merging).
const MAX_RANGES: usize = 8192;
/// The most images listed.
const MAX_MODULES: usize = 2048;
/// The output buffer, also the line buffer for reading `/proc/self/maps`.
const BUFFER: usize = 64 << 10;
/// The granularity at which memory is checked for readability.
const PAGE: u64 = 4096;
/// Bytes below the stack pointer a leaf function may use without moving it.
const RED_ZONE: u64 = 128;
/// How much of the crashing thread's stack is kept, from the red zone up.
const CRASH_STACK: u64 = 8 << 20;
/// How much of every other thread's stack is kept.
const OTHER_STACK: u64 = 1 << 20;
/// How much is kept above a stack pointer whose region could not be found.
const UNKNOWN_STACK: u64 = 64 << 10;
/// Bytes kept on each side of the crashing pc, for disassembly.
const AROUND_PC: u64 = 2048;
/// Bytes kept on each side of a crashing-thread register that points at readable memory.
const AROUND_REGISTER: u64 = 512;
/// The cap on all memory in the dump.
const TOTAL_MEMORY: u64 = 256 << 20;

const SIGNATURE: u32 = 0x504d_444d; // "MDMP"
const VERSION: u32 = 0xa793;
const HEADER_SIZE: u64 = 32;

const THREAD_LIST_STREAM: u32 = 3;
const MODULE_LIST_STREAM: u32 = 4;
const MEMORY_LIST_STREAM: u32 = 5;
const EXCEPTION_STREAM: u32 = 6;
const SYSTEM_INFO_STREAM: u32 = 7;
const MISC_INFO_STREAM: u32 = 15;
const BREAKPAD_INFO_STREAM: u32 = 0x4767_0001;
#[cfg(target_os = "linux")]
const LINUX_MAPS_STREAM: u32 = 0x4767_0009;
const STREAMS: usize = if cfg!(target_os = "linux") { 8 } else { 7 };

#[cfg(target_arch = "aarch64")]
const ARCHITECTURE: u16 = 12;
#[cfg(target_arch = "x86_64")]
const ARCHITECTURE: u16 = 9;
#[cfg(target_os = "macos")]
const PLATFORM: u32 = 0x8101;
#[cfg(target_os = "linux")]
const PLATFORM: u32 = 0x8201;

/// The size of a thread context record: Microsoft `CONTEXT_ARM64` or `CONTEXT_AMD64`.
#[cfg(target_arch = "aarch64")]
const CONTEXT_SIZE: u64 = 912;
#[cfg(target_arch = "x86_64")]
const CONTEXT_SIZE: u64 = 1232;

/// `MINIDUMP_LOCATION_DESCRIPTOR`: a span of the file.
#[derive(Clone, Copy, Default)]
struct Location {
    size: u32,
    rva: u32,
}

/// A thread in the dump.
#[derive(Clone, Copy)]
struct Thread {
    id: u32,
    registers: Registers,
    /// The end of the memory region holding the stack pointer, when known.
    region_end: Option<u64>,
    /// The stack range to keep: the red zone below the stack pointer up to the capped region end.
    stack: (u64, u64),
    context: Location,
    /// Its port, held (and the thread suspended) until the dump is written; 0 when neither.
    #[cfg(target_os = "macos")]
    port: u32,
}

impl Thread {
    const EMPTY: Self = Self::new(
        0,
        &Registers {
            gpr: [0; GPRS],
            sp: 0,
            pc: 0,
            flags: 0,
        },
    );

    const fn new(id: u32, registers: &Registers) -> Self {
        Self {
            id,
            registers: *registers,
            region_end: None,
            stack: (0, 0),
            context: Location { size: 0, rva: 0 },
            #[cfg(target_os = "macos")]
            port: 0,
        }
    }
}

/// A readable memory range in the dump, and where its bytes are in the file.
#[derive(Clone, Copy)]
struct Range {
    start: u64,
    end: u64,
    rva: u32,
}

/// An image's entry in the module list.
#[derive(Clone, Copy)]
struct Module {
    base: u64,
    size: u32,
    name: u32,
    record: Location,
}

/// The tables [`write`] fills, static so a dump allocates nothing.
struct Work {
    threads: [Thread; MAX_THREADS],
    thread_count: usize,
    ranges: [Range; MAX_RANGES],
    modules: [Module; MAX_MODULES],
    buffer: [u8; BUFFER],
}

impl Work {
    fn push_thread(&mut self, thread: &Thread) {
        if let Some(slot) = self.threads.get_mut(self.thread_count) {
            *slot = *thread;
            self.thread_count += 1;
        }
    }
}

struct Workspace {
    busy: AtomicBool,
    cell: UnsafeCell<Work>,
}

// SAFETY: `cell` is only touched by the holder of `busy`.
unsafe impl Sync for Workspace {}

static WORK: Workspace = Workspace {
    busy: AtomicBool::new(false),
    cell: UnsafeCell::new(Work {
        threads: [Thread::EMPTY; MAX_THREADS],
        thread_count: 0,
        ranges: [Range {
            start: 0,
            end: 0,
            rva: 0,
        }; MAX_RANGES],
        modules: [Module {
            base: 0,
            size: 0,
            name: 0,
            record: Location { size: 0, rva: 0 },
        }; MAX_MODULES],
        buffer: [0; BUFFER],
    }),
};

/// The last errno.
fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Writes all of `bytes` to `fd` at `offset`, or at its file position without one.
fn write_all(fd: c_int, mut bytes: &[u8], mut offset: Option<u64>) -> Result<(), i32> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a live buffer of `bytes.len()` bytes.
        let written = unsafe {
            match offset {
                Some(at) => libc::pwrite(fd, bytes.as_ptr().cast(), bytes.len(), at as libc::off_t),
                None => libc::write(fd, bytes.as_ptr().cast(), bytes.len()),
            }
        };
        match usize::try_from(written) {
            Ok(0) => return Err(libc::EIO),
            Ok(written) => {
                bytes = &bytes[written..];
                offset = offset.map(|at| at + written as u64);
            }
            Err(_) if errno() == libc::EINTR => {}
            Err(_) => return Err(errno()),
        }
    }
    Ok(())
}

/// The dump file being written front to back through a fixed buffer.
struct Out<'b> {
    fd: c_int,
    /// The file offset of the next byte.
    pos: u64,
    buffer: &'b mut [u8; BUFFER],
    len: usize,
}

impl Out<'_> {
    fn flush(&mut self) -> Result<(), i32> {
        write_all(self.fd, &self.buffer[..self.len], None)?;
        self.len = 0;
        Ok(())
    }

    /// The free tail of the buffer (never empty); [`Out::advance`] commits what was filled in.
    fn space(&mut self) -> Result<&mut [u8], i32> {
        if self.len == BUFFER {
            self.flush()?;
        }
        Ok(&mut self.buffer[self.len..])
    }

    const fn advance(&mut self, filled: usize) {
        self.len += filled;
        self.pos += filled as u64;
    }

    fn put(&mut self, mut bytes: &[u8]) -> Result<(), i32> {
        while !bytes.is_empty() {
            let space = self.space()?;
            let n = space.len().min(bytes.len());
            space[..n].copy_from_slice(&bytes[..n]);
            self.advance(n);
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn u16(&mut self, value: u16) -> Result<(), i32> {
        self.put(&value.to_le_bytes())
    }

    fn u32(&mut self, value: u32) -> Result<(), i32> {
        self.put(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<(), i32> {
        self.put(&value.to_le_bytes())
    }

    fn zeros(&mut self, mut count: u64) -> Result<(), i32> {
        while count > 0 {
            let space = self.space()?;
            let n = space
                .len()
                .min(usize::try_from(count).unwrap_or(usize::MAX));
            space[..n].fill(0);
            self.advance(n);
            count -= n as u64;
        }
        Ok(())
    }

    /// Pads to an 8-byte boundary and returns the offset there.
    fn align(&mut self) -> Result<u32, i32> {
        self.zeros(self.pos.next_multiple_of(8) - self.pos)?;
        self.rva()
    }

    fn rva(&self) -> Result<u32, i32> {
        u32::try_from(self.pos).map_err(|_| libc::EFBIG)
    }

    /// The span from `rva` to here.
    fn since(&self, rva: u32) -> Result<Location, i32> {
        Ok(Location {
            size: self.rva()? - rva,
            rva,
        })
    }

    /// A `MINIDUMP_STRING`: the UTF-16LE byte length, the text (invalid UTF-8 as U+FFFD) and a
    /// NUL; its offset.
    fn string(&mut self, text: &[u8]) -> Result<u32, i32> {
        let units = || {
            text.utf8_chunks().flat_map(|chunk| {
                let invalid = (!chunk.invalid().is_empty()).then_some(0xfffd);
                chunk.valid().encode_utf16().chain(invalid)
            })
        };
        let rva = self.align()?;
        self.u32(units().count() as u32 * 2)?;
        for unit in units() {
            self.u16(unit)?;
        }
        self.u16(0)?;
        Ok(rva)
    }

    /// Copies `[start, end)` of this process's memory, zero-filling pages that became unreadable
    /// since they were planned.
    fn memory(&mut self, start: u64, end: u64) -> Result<(), i32> {
        let mut at = start;
        while at < end {
            let space = self.space()?;
            let want = space
                .len()
                .min(usize::try_from(end - at).unwrap_or(usize::MAX));
            let mut done = memory::read(at, &mut space[..want]);
            if done < want {
                let hole = (PAGE - (at + done as u64) % PAGE).min((want - done) as u64) as usize;
                space[done..done + hole].fill(0);
                done += hole;
            }
            self.advance(done);
            at += done as u64;
        }
        Ok(())
    }
}

/// The stream directory, filled in as streams are written.
struct Directory {
    entries: [(u32, Location); STREAMS],
    len: usize,
}

impl Directory {
    const fn add(&mut self, kind: u32, location: Location) {
        self.entries[self.len] = (kind, location);
        self.len += 1;
    }
}

/// Lays out and writes the dump; the threads are stopped.
fn emit(fd: c_int, dump: &Dump<'_>, work: &mut Work) -> Result<u64, i32> {
    let Work {
        threads,
        thread_count,
        ranges,
        modules,
        buffer,
    } = work;
    let threads = &mut threads[..*thread_count];
    threads::regions(threads, &mut buffer[..]);
    let ranges = plan(dump, threads, ranges);

    let mut out = Out {
        fd,
        pos: 0,
        buffer,
        len: 0,
    };
    let mut directory = Directory {
        entries: [(0, Location::default()); STREAMS],
        len: 0,
    };
    out.zeros(HEADER_SIZE + 12 * STREAMS as u64)?;

    directory.add(SYSTEM_INFO_STREAM, system_info(&mut out)?);

    let rva = out.align()?;
    out.u32(24)?; // SizeOfInfo: MINIDUMP_MISC_INFO
    out.u32(1)?; // MINIDUMP_MISC1_PROCESS_ID
    // SAFETY: `getpid` has no preconditions.
    out.u32(unsafe { libc::getpid() } as u32)?;
    out.zeros(12)?;
    directory.add(MISC_INFO_STREAM, out.since(rva)?);

    let rva = out.align()?;
    // Readers leave the dump-writing thread out of the stack walk, so it is only named when
    // it is not the crashing thread (which is not in the thread list then).
    let writer = threads::current();
    let dump_valid = u32::from(writer != dump.fault.thread);
    out.u32(dump_valid | 2)?; // MD_BREAKPAD_INFO_VALID_{DUMP,REQUESTING}_THREAD_ID
    out.u32(writer as u32)?;
    out.u32(dump.fault.thread as u32)?;
    directory.add(BREAKPAD_INFO_STREAM, out.since(rva)?);

    for thread in threads.iter_mut() {
        let rva = out.align()?;
        context(&mut out, &thread.registers)?;
        thread.context = out.since(rva)?;
    }

    for range in ranges.iter_mut() {
        range.rva = out.rva()?;
        out.memory(range.start, range.end)?;
    }

    let rva = out.align()?;
    out.u32(threads.len() as u32)?;
    for thread in threads.iter() {
        let (start, stack) = stack_memory(ranges, thread);
        out.u32(thread.id)?;
        out.zeros(12 + 8)?; // SuspendCount, PriorityClass, Priority, Teb
        out.u64(start)?;
        location(&mut out, stack)?;
        location(&mut out, thread.context)?;
    }
    directory.add(THREAD_LIST_STREAM, out.since(rva)?);

    let rva = out.align()?;
    out.u32(ranges.len() as u32)?;
    for range in ranges.iter() {
        out.u64(range.start)?;
        out.u32((range.end - range.start) as u32)?;
        out.u32(range.rva)?;
    }
    directory.add(MEMORY_LIST_STREAM, out.since(rva)?);

    let rva = out.align()?;
    let (code, flags, address) = exception(dump.fault, dump.registers.pc);
    out.u32(dump.fault.thread as u32)?;
    out.u32(0)?;
    out.u32(code)?;
    out.u32(flags)?;
    out.u64(0)?; // ExceptionRecord
    out.u64(address)?;
    out.zeros(8 + 15 * 8)?; // NumberParameters, alignment, ExceptionInformation
    location(&mut out, threads[0].context)?;
    directory.add(EXCEPTION_STREAM, out.since(rva)?);

    let modules = module_records(&mut out, modules)?;
    let rva = out.align()?;
    out.u32(modules.len() as u32)?;
    for module in modules {
        out.u64(module.base)?;
        out.u32(module.size)?;
        out.zeros(8)?; // CheckSum, TimeDateStamp
        out.u32(module.name)?;
        out.zeros(13 * 4)?; // VS_FIXEDFILEINFO
        location(&mut out, module.record)?;
        out.zeros(8 + 16)?; // MiscRecord, Reserved0, Reserved1
    }
    directory.add(MODULE_LIST_STREAM, out.since(rva)?);

    #[cfg(target_os = "linux")]
    directory.add(LINUX_MAPS_STREAM, linux_maps(&mut out)?);

    out.flush()?;
    let mut head = [0u8; HEADER_SIZE as usize + 12 * STREAMS];
    // SAFETY: `time` accepts a null result pointer.
    let now = unsafe { libc::time(core::ptr::null_mut()) } as u32;
    let fields = [
        SIGNATURE,
        VERSION,
        directory.len as u32,
        HEADER_SIZE as u32,
        0,
        now,
    ];
    for (slot, field) in head.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        *slot = field.to_le_bytes();
    }
    let entries = head[HEADER_SIZE as usize..].as_chunks_mut::<12>().0;
    for (slot, &(kind, location)) in entries.iter_mut().zip(&directory.entries[..directory.len]) {
        slot[..4].copy_from_slice(&kind.to_le_bytes());
        slot[4..8].copy_from_slice(&location.size.to_le_bytes());
        slot[8..].copy_from_slice(&location.rva.to_le_bytes());
    }
    write_all(fd, &head, Some(0))?;
    Ok(out.pos)
}

fn location(out: &mut Out<'_>, location: Location) -> Result<(), i32> {
    out.u32(location.size)?;
    out.u32(location.rva)
}

/// The memory to keep, sorted and merged, readable when planned. In priority order until the
/// total cap: the crashing thread's stack, the code around its pc, memory around its registers,
/// the other threads' stacks, then [`Dump::memory`].
fn plan<'r>(dump: &Dump<'_>, threads: &mut [Thread], ranges: &'r mut [Range]) -> &'r mut [Range] {
    let mut plan = Plan {
        ranges,
        len: 0,
        budget: TOTAL_MEMORY,
    };
    for (index, thread) in threads.iter_mut().enumerate() {
        let cap = if index == 0 { CRASH_STACK } else { OTHER_STACK };
        let sp = thread.registers.sp;
        let start = sp.saturating_sub(RED_ZONE);
        let end = match thread.region_end {
            Some(end) if end > sp => end.min(start.saturating_add(cap)),
            _ => sp.saturating_add(UNKNOWN_STACK),
        };
        thread.stack = (start, end);
    }
    let around = |value: u64, by: u64| (value.saturating_sub(by), value.saturating_add(by));
    if let Some((crashing, others)) = threads.split_first() {
        plan.add(crashing.stack);
        plan.add(around(dump.registers.pc, AROUND_PC));
        for &value in &dump.registers.gpr {
            if memory::readable(value, 1) {
                plan.add(around(value, AROUND_REGISTER));
            }
        }
        for thread in others {
            plan.add(thread.stack);
        }
    }
    for &(start, len) in dump.memory {
        plan.add((start, start.saturating_add(len)));
    }
    let ranges = &mut plan.ranges[..plan.len];
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged = 0;
    for index in 0..ranges.len() {
        let range = ranges[index];
        if merged > 0 && range.start <= ranges[merged - 1].end {
            let last = &mut ranges[merged - 1];
            last.end = last.end.max(range.end);
        } else {
            ranges[merged] = range;
            merged += 1;
        }
    }
    &mut ranges[..merged]
}

/// Memory ranges being collected for [`plan`].
struct Plan<'r> {
    ranges: &'r mut [Range],
    len: usize,
    /// Bytes still allowed under [`TOTAL_MEMORY`].
    budget: u64,
}

impl Plan<'_> {
    /// Adds the readable pages of `[start, end)` while there is room.
    fn add(&mut self, (start, end): (u64, u64)) {
        let mut at = start;
        while at < end && self.budget > 0 {
            let next = (at | (PAGE - 1)).saturating_add(1).min(end);
            if memory::readable(at, 1) {
                let piece = next.min(at.saturating_add(self.budget));
                self.budget -= piece - at;
                match self.ranges[..self.len].last_mut() {
                    Some(last) if last.end == at => last.end = piece,
                    _ => {
                        let Some(slot) = self.ranges.get_mut(self.len) else {
                            return;
                        };
                        *slot = Range {
                            start: at,
                            end: piece,
                            rva: 0,
                        };
                        self.len += 1;
                    }
                }
            }
            at = next;
        }
    }
}

/// The start and file span of `thread`'s stack in the dump: the part of its kept stack range in
/// the memory range holding its stack pointer.
fn stack_memory(ranges: &[Range], thread: &Thread) -> (u64, Location) {
    let sp = thread.registers.sp;
    let (start, end) = thread.stack;
    let index = ranges.partition_point(|range| range.end <= sp);
    match ranges.get(index) {
        Some(range) if range.start <= sp => {
            let from = start.max(range.start);
            let to = end.min(range.end);
            let location = Location {
                size: (to - from) as u32,
                rva: range.rva + (from - range.start) as u32,
            };
            (from, location)
        }
        _ => (sp, Location::default()),
    }
}

/// Writes each image's name and `CodeView` record into the file and returns their module entries
/// (at most [`MAX_MODULES`]).
fn module_records<'m>(out: &mut Out<'_>, modules: &'m mut [Module]) -> Result<&'m [Module], i32> {
    let mut count = 0;
    let mut result = Ok(());
    images::for_each(|image| {
        if result.is_ok() && count < modules.len() {
            result = module(out, image).map(|module| {
                modules[count] = module;
                count += 1;
            });
        }
    });
    result.map(|()| &modules[..count])
}

/// Writes `image`'s name and `CodeView` record: `RSDS` (`CV_INFO_PDB70`) with the Mach-O UUID as
/// its GUID, or `BpEL` with the ELF build id.
fn module(out: &mut Out<'_>, image: &images::Image) -> Result<Module, i32> {
    let path = image.path.to_bytes();
    let name = out.string(path)?;
    let rva = out.align()?;
    let id = image.id.as_bytes();
    if cfg!(target_os = "macos") {
        // The GUID's first three fields are stored big-endian, as Breakpad does, so the debug
        // id reads as the UUID; age 0.
        let mut guid = [0; 16];
        let len = id.len().min(16);
        guid[..len].copy_from_slice(&id[..len]);
        guid[..4].reverse();
        guid[4..6].reverse();
        guid[6..8].reverse();
        out.put(b"RSDS")?;
        out.put(&guid)?;
        out.u32(0)?;
        out.put(path)?;
        out.put(&[0])?;
    } else if !id.is_empty() {
        out.put(b"BpEL")?;
        out.put(id)?;
    }
    let record = if out.pos == u64::from(rva) {
        Location::default()
    } else {
        out.since(rva)?
    };
    Ok(Module {
        base: image.base,
        size: u32::try_from(image.size).unwrap_or(u32::MAX),
        name,
        record,
    })
}

/// `MINIDUMP_SYSTEM_INFO` and its OS description string.
fn system_info(out: &mut Out<'_>) -> Result<Location, i32> {
    let mut text = [0; 512];
    let (version, description) = os_version(&mut text);
    let csd = out.string(description)?;
    let (level, revision, cpu) = cpu();
    // SAFETY: `sysconf` has no preconditions.
    let processors = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.clamp(1, 255) as u8;
    let rva = out.align()?;
    out.u16(ARCHITECTURE)?;
    out.u16(level)?;
    out.u16(revision)?;
    out.put(&[processors, 0])?;
    for part in version {
        out.u32(part)?;
    }
    out.u32(PLATFORM)?;
    out.u32(csd)?;
    out.u32(0)?; // SuiteMask, Reserved2
    out.put(&cpu)?;
    out.since(rva)
}

/// The leading dotted decimal numbers of `text` ("26.1", "6.8.0-45-generic").
fn version_numbers(text: &[u8]) -> [u32; 3] {
    let mut parts = [0; 3];
    let digits = text.split(|&byte| byte == b'.').map(|part| {
        part.iter()
            .take_while(|byte| byte.is_ascii_digit())
            .fold(0u32, |value, &digit| {
                value
                    .saturating_mul(10)
                    .saturating_add(u32::from(digit - b'0'))
            })
    });
    for (slot, value) in parts.iter_mut().zip(digits) {
        *slot = value;
    }
    parts
}

/// The OS version (major, minor, patch) and a description for `CSDVersion`, written into `text`:
/// the macOS build ("25B78").
#[cfg(target_os = "macos")]
fn os_version(text: &mut [u8]) -> ([u32; 3], &[u8]) {
    let sysctl = |name: &core::ffi::CStr, out: &mut [u8]| -> usize {
        let mut len = out.len();
        // SAFETY: `out` has room for `len` bytes; nothing is set.
        let result = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                out.as_mut_ptr().cast(),
                &raw mut len,
                core::ptr::null_mut(),
                0,
            )
        };
        if result == 0 {
            out[..len.min(out.len())]
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or_else(|| len.min(out.len()))
        } else {
            0
        }
    };
    let mut product = [0; 64];
    let len = sysctl(c"kern.osproductversion", &mut product);
    let version = version_numbers(&product[..len]);
    let len = sysctl(c"kern.osversion", text);
    (version, &text[..len])
}

/// The kernel version (major, minor, patch) and a description for `CSDVersion`, written into
/// `text`: `uname`'s system, release, version and machine, as Breakpad writes them.
#[cfg(target_os = "linux")]
fn os_version(text: &mut [u8]) -> ([u32; 3], &[u8]) {
    // SAFETY: plain C storage `uname` fills.
    let mut name: libc::utsname = unsafe { core::mem::zeroed() };
    // SAFETY: `name` is writable.
    if unsafe { libc::uname(&raw mut name) } != 0 {
        return ([0; 3], &[]);
    }
    let field = |field: &[libc::c_char]| -> &[u8] {
        // SAFETY: `c_char` and `u8` have the same layout.
        let bytes =
            unsafe { core::slice::from_raw_parts(field.as_ptr().cast::<u8>(), field.len()) };
        bytes.split(|&byte| byte == 0).next().unwrap_or_default()
    };
    let mut len = 0;
    for (index, part) in [
        &name.sysname[..],
        &name.release,
        &name.version,
        &name.machine,
    ]
    .into_iter()
    .enumerate()
    {
        let part = field(part);
        let separator = usize::from(index > 0);
        if len + separator + part.len() > text.len() {
            break;
        }
        if separator == 1 {
            text[len] = b' ';
        }
        text[len + separator..len + separator + part.len()].copy_from_slice(part);
        len += separator + part.len();
    }
    (version_numbers(field(&name.release)), &text[..len])
}

/// `ProcessorLevel`, `ProcessorRevision` and the `CPU_INFORMATION` union from `cpuid`.
#[cfg(target_arch = "x86_64")]
fn cpu() -> (u16, u16, [u8; 24]) {
    use core::arch::x86_64::__cpuid;
    let vendor = __cpuid(0);
    let info = __cpuid(1);
    let mut family = (info.eax >> 8) & 0xf;
    let mut model = (info.eax >> 4) & 0xf;
    if family == 0xf {
        family += (info.eax >> 20) & 0xff;
    }
    if family == 0x6 || family >= 0xf {
        model += ((info.eax >> 16) & 0xf) << 4;
    }
    let mut cpu = [0; 24];
    let words = [vendor.ebx, vendor.edx, vendor.ecx, info.eax, info.edx];
    for (slot, word) in cpu.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *slot = word.to_le_bytes();
    }
    (family as u16, ((model << 8) | (info.eax & 0xf)) as u16, cpu)
}

/// `ProcessorLevel`, `ProcessorRevision` and the `CPU_INFORMATION` union: none on arm64.
#[cfg(target_arch = "aarch64")]
const fn cpu() -> (u16, u16, [u8; 24]) {
    (0, 0, [0; 24])
}

/// A Microsoft `CONTEXT_ARM64` with the control and integer registers.
#[cfg(target_arch = "aarch64")]
fn context(out: &mut Out<'_>, registers: &Registers) -> Result<(), i32> {
    out.u32(0x0040_0003)?; // CONTEXT_ARM64 | CONTROL | INTEGER
    out.u32(registers.flags as u32)?;
    for &value in &registers.gpr {
        out.u64(value)?;
    }
    out.u64(registers.sp)?;
    out.u64(registers.pc)?;
    out.zeros(CONTEXT_SIZE - 272) // V0–V31, FPCR, FPSR, debug registers
}

/// A `CONTEXT_AMD64` with the control and integer registers.
#[cfg(target_arch = "x86_64")]
fn context(out: &mut Out<'_>, registers: &Registers) -> Result<(), i32> {
    out.zeros(48)?; // P1Home–P6Home
    out.u32(0x0010_0003)?; // CONTEXT_AMD64 | CONTROL | INTEGER
    out.zeros(4 + 12)?; // MxCsr, segment registers
    out.u32(registers.flags as u32)?;
    out.zeros(48)?; // Dr0–Dr7
    for &value in &registers.gpr {
        out.u64(value)?;
    }
    out.u64(registers.pc)?;
    out.zeros(CONTEXT_SIZE - 256) // FltSave, vector registers, debug control
}

/// The exception record's code, flags and address: the Mach exception the kernel turned into
/// the signal, as Breakpad records it on macOS.
#[cfg(target_os = "macos")]
const fn exception(fault: &Fault, pc: u64) -> (u32, u32, u64) {
    const EXC_BAD_ACCESS: u32 = 1;
    const EXC_BAD_INSTRUCTION: u32 = 2;
    const EXC_ARITHMETIC: u32 = 3;
    const EXC_SOFTWARE: u32 = 5;
    const EXC_BREAKPOINT: u32 = 6;
    const KERN_INVALID_ADDRESS: u32 = 1;
    const KERN_PROTECTION_FAILURE: u32 = 2;
    const EXC_UNIX_ABORT: u32 = 0x10002;
    const EXC_SOFT_SIGNAL: u32 = 0x10003;
    const SEGV_ACCERR: i32 = 2;
    /// `EXC_ARM_BREAKPOINT` / `EXC_I386_BPT`.
    const BREAKPOINT: u32 = if cfg!(target_arch = "aarch64") { 1 } else { 2 };
    let at = if fault.address == 0 {
        pc
    } else {
        fault.address
    };
    match fault.signal {
        libc::SIGSEGV if fault.code == SEGV_ACCERR => {
            (EXC_BAD_ACCESS, KERN_PROTECTION_FAILURE, fault.address)
        }
        libc::SIGSEGV => (EXC_BAD_ACCESS, KERN_INVALID_ADDRESS, fault.address),
        libc::SIGBUS => (EXC_BAD_ACCESS, KERN_PROTECTION_FAILURE, fault.address),
        libc::SIGILL => (EXC_BAD_INSTRUCTION, 1, at),
        libc::SIGFPE => (EXC_ARITHMETIC, 0, at),
        libc::SIGTRAP => (EXC_BREAKPOINT, BREAKPOINT, at),
        libc::SIGABRT => (EXC_SOFTWARE, EXC_UNIX_ABORT, at),
        // The subcode of a soft signal is its number; lldb stops the core's thread on it.
        _ => (EXC_SOFTWARE, EXC_SOFT_SIGNAL, fault.signal as u64),
    }
}

/// The exception record's code, flags and address: the signal number, `si_code` and `si_addr`,
/// as Breakpad records them on Linux.
#[cfg(target_os = "linux")]
const fn exception(fault: &Fault, _pc: u64) -> (u32, u32, u64) {
    (fault.signal as u32, fault.code as u32, fault.address)
}

/// Copies `/proc/self/maps` into the file.
#[cfg(target_os = "linux")]
fn linux_maps(out: &mut Out<'_>) -> Result<Location, i32> {
    let rva = out.align()?;
    // SAFETY: the path is NUL-terminated.
    let fd = unsafe {
        libc::open(
            c"/proc/self/maps".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return out.since(rva);
    }
    let result = loop {
        let space = match out.space() {
            Ok(space) => space,
            Err(error) => break Err(error),
        };
        // SAFETY: `space` is writable for its length.
        let read = unsafe { libc::read(fd, space.as_mut_ptr().cast(), space.len()) };
        match usize::try_from(read) {
            Ok(0) => break Ok(()),
            Ok(read) => out.advance(read),
            Err(_) if errno() == libc::EINTR => {}
            Err(_) => break Ok(()),
        }
    };
    // SAFETY: `fd` is ours.
    unsafe { libc::close(fd) };
    result?;
    out.since(rva)
}

#[cfg(target_os = "macos")]
mod threads {
    use super::{Dump, Registers, Thread, Work};

    const THREAD_STATE: i32 = if cfg!(target_arch = "aarch64") {
        6 // ARM_THREAD_STATE64
    } else {
        4 // x86_THREAD_STATE64
    };
    #[cfg(target_arch = "aarch64")]
    type ThreadState = libc::__darwin_arm_thread_state64;
    #[cfg(target_arch = "x86_64")]
    type ThreadState = libc::__darwin_x86_thread_state64;
    const VM_REGION_BASIC_INFO_64: i32 = 9;

    unsafe extern "C" {
        /// This task's port (what `mach_task_self()` returns).
        static mach_task_self_: u32;
        fn thread_suspend(thread: u32) -> i32;
        fn thread_resume(thread: u32) -> i32;
        fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut i32,
            count: *mut u32,
            object: *mut u32,
        ) -> i32;
    }

    /// The calling thread's id (`pthread_threadid_np`).
    pub fn current() -> u64 {
        let mut id = 0;
        // SAFETY: thread 0 means the calling thread; `id` is writable.
        unsafe { libc::pthread_threadid_np(0, &raw mut id) };
        id
    }

    /// The system-wide id of the thread behind `port` (`THREAD_IDENTIFIER_INFO`).
    fn id(port: u32) -> Option<u64> {
        let mut info = [0u64; 3];
        let mut count = 6;
        // SAFETY: `info` has room for `count` words.
        let result = unsafe {
            libc::thread_info(
                port,
                libc::THREAD_IDENTIFIER_INFO as u32,
                info.as_mut_ptr().cast(),
                &raw mut count,
            )
        };
        (result == 0).then_some(info[0])
    }

    /// The registers of the suspended thread behind `port`.
    fn state(port: u32) -> Option<Registers> {
        // SAFETY: plain C storage `thread_get_state` fills.
        let mut state: ThreadState = unsafe { core::mem::zeroed() };
        let mut count = (size_of::<ThreadState>() / 4) as u32;
        // SAFETY: `state` has room for `count` words.
        let result = unsafe {
            thread_get_state(port, THREAD_STATE, (&raw mut state).cast(), &raw mut count)
        };
        (result == 0).then(|| Registers::from_mach(&state))
    }

    /// Records the crashing thread, then suspends every other thread but the calling one and
    /// records its registers.
    pub fn pause(dump: &Dump<'_>, work: &mut Work) {
        let crashing = dump.fault.thread;
        work.push_thread(&Thread::new(crashing as u32, dump.registers));
        let me = current();
        // SAFETY: `mach_task_self` has no preconditions.
        let task = unsafe { mach_task_self_ };
        let mut list: libc::thread_act_array_t = core::ptr::null_mut();
        let mut count = 0;
        // SAFETY: both out-pointers are writable.
        if unsafe { libc::task_threads(task, &raw mut list, &raw mut count) } != 0 {
            return;
        }
        // SAFETY: the kernel returned `count` ports at `list`.
        let ports = unsafe { core::slice::from_raw_parts(list, count as usize) };
        for &port in ports {
            let keep = id(port)
                .filter(|&id| id != crashing && id != me && work.thread_count < work.threads.len())
                // SAFETY: `port` names a thread of this task other than the calling one.
                .filter(|_| unsafe { thread_suspend(port) } == 0)
                .map(|id| {
                    let registers = state(port);
                    if let Some(registers) = &registers {
                        let mut thread = Thread::new(id as u32, registers);
                        thread.port = port;
                        work.push_thread(&thread);
                    } else {
                        // SAFETY: suspended just above.
                        unsafe { thread_resume(port) };
                    }
                    registers.is_some()
                });
            if keep != Some(true) {
                // SAFETY: `task_threads` gave this send right to us.
                unsafe { mach_port_deallocate(task, port) };
            }
        }
        // SAFETY: the array `task_threads` allocated in this task.
        unsafe { mach_vm_deallocate(task, list.addr() as u64, u64::from(count) * 4) };
    }

    /// Resumes the threads [`pause`] suspended and drops their ports.
    pub fn resume(work: &mut Work) {
        // SAFETY: `mach_task_self` has no preconditions.
        let task = unsafe { mach_task_self_ };
        for thread in &mut work.threads[..work.thread_count] {
            if thread.port != 0 {
                // SAFETY: `pause` suspended this thread once and holds the port.
                unsafe {
                    thread_resume(thread.port);
                    mach_port_deallocate(task, thread.port);
                }
                thread.port = 0;
            }
        }
    }

    /// Finds the end of the VM region holding each thread's stack pointer.
    pub fn regions(threads: &mut [Thread], _buffer: &mut [u8]) {
        // SAFETY: `mach_task_self` has no preconditions.
        let task = unsafe { mach_task_self_ };
        for thread in threads {
            let sp = thread.registers.sp;
            let (mut address, mut size, mut object) = (sp, 0, 0);
            let mut info = [0i32; 16];
            let mut count = 9; // VM_REGION_BASIC_INFO_COUNT_64
            // SAFETY: every out-pointer is writable; `info` has room for `count` words.
            let result = unsafe {
                mach_vm_region(
                    task,
                    &raw mut address,
                    &raw mut size,
                    VM_REGION_BASIC_INFO_64,
                    info.as_mut_ptr(),
                    &raw mut count,
                    &raw mut object,
                )
            };
            if result == 0 && address <= sp {
                thread.region_end = Some(address + size);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod threads {
    use core::cell::UnsafeCell;
    use core::ffi::{c_int, c_void};
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};

    use super::{Dump, MAX_THREADS, Registers, Thread, Work};

    const IDLE: u8 = 0;
    const REQUESTED: u8 = 1;
    const WRITING: u8 = 2;
    const CAPTURED: u8 = 3;
    /// How long the writer waits for all threads to answer.
    const ANSWER_NS: u64 = 200_000_000;
    /// How long a captured thread waits to be released if the writer never does.
    const HOLD_NS: u64 = 10_000_000_000;

    /// One thread asked to report its registers.
    struct Slot {
        tid: AtomicI32,
        state: AtomicU8,
        registers: UnsafeCell<Registers>,
    }

    // SAFETY: `registers` is written by the signal handler of thread `tid` between claiming the
    // slot (REQUESTED → WRITING) and publishing CAPTURED, and read by the writer only after it
    // sees CAPTURED.
    unsafe impl Sync for Slot {}

    static SLOTS: [Slot; MAX_THREADS] = [const {
        Slot {
            tid: AtomicI32::new(0),
            state: AtomicU8::new(IDLE),
            registers: UnsafeCell::new(Thread::EMPTY.registers),
        }
    }; MAX_THREADS];
    /// Set while the dump is written: captured threads wait in the handler until it clears.
    static HOLD: AtomicBool = AtomicBool::new(false);
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    /// The real-time signal that asks a thread for its registers.
    fn capture_signal() -> c_int {
        libc::SIGRTMAX() - 1
    }

    /// The calling thread's tid.
    pub fn current() -> u64 {
        // SAFETY: `gettid` has no preconditions.
        u64::from(unsafe { libc::gettid() }.cast_unsigned())
    }

    fn now_ns() -> u64 {
        // SAFETY: plain C storage `clock_gettime` fills.
        let mut time: libc::timespec = unsafe { core::mem::zeroed() };
        // SAFETY: `time` is writable.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    }

    fn nap() {
        let time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 100_000,
        };
        // SAFETY: `time` is a valid duration; the remainder is not wanted.
        unsafe { libc::nanosleep(&raw const time, core::ptr::null_mut()) };
    }

    /// The capture signal's handler: if this thread was asked, records its registers and waits
    /// until the dump is written.
    extern "C" fn capture(_signal: c_int, _info: *mut libc::siginfo_t, context: *mut c_void) {
        // SAFETY: the calling thread's errno, restored before returning.
        let saved = unsafe { *libc::__errno_location() };
        // SAFETY: `gettid` has no preconditions.
        let tid = unsafe { libc::gettid() };
        let slot = SLOTS
            .iter()
            .find(|slot| slot.tid.load(Ordering::Acquire) == tid);
        if let Some(slot) = slot
            && slot
                .state
                .compare_exchange(REQUESTED, WRITING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            // SAFETY: WRITING gives this handler the slot; `context` is the kernel's
            // `ucontext_t` for an SA_SIGINFO handler.
            unsafe { *slot.registers.get() = Registers::from_ucontext(context) };
            slot.state.store(CAPTURED, Ordering::Release);
            let start = now_ns();
            while HOLD.load(Ordering::Acquire) && now_ns() - start < HOLD_NS {
                nap();
            }
        }
        // SAFETY: as above.
        unsafe { *libc::__errno_location() = saved };
    }

    /// Installs [`capture`] for the capture signal once; it stays installed, so a request
    /// delivered late finds no slot and returns instead of killing the process.
    fn install() -> bool {
        if INSTALLED.load(Ordering::Acquire) {
            return true;
        }
        // SAFETY: plain C storage, filled in below.
        let mut action: libc::sigaction = unsafe { core::mem::zeroed() };
        action.sa_sigaction =
            capture as extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
        // SAFETY: `action` is a valid disposition for a real-time signal.
        let installed = unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(capture_signal(), &raw const action, core::ptr::null_mut()) == 0
        };
        INSTALLED.store(installed, Ordering::Release);
        installed
    }

    /// Calls `f` with the tid of every thread of this process (`/proc/self/task`).
    fn tasks(mut f: impl FnMut(i32)) {
        #[repr(align(8))]
        struct Entries([u8; 4096]);
        // SAFETY: the path is NUL-terminated.
        let fd = unsafe {
            libc::open(
                c"/proc/self/task".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return;
        }
        let mut entries = Entries([0; 4096]);
        loop {
            // SAFETY: `entries` is writable for its length.
            let read = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    fd,
                    entries.0.as_mut_ptr(),
                    entries.0.len(),
                )
            };
            let Ok(read @ 1..) = usize::try_from(read) else {
                break;
            };
            let mut at = 0;
            // `linux_dirent64`: inode, offset, record length (u16 at 16), type, name.
            while at + 19 < read {
                let length =
                    usize::from(u16::from_ne_bytes([entries.0[at + 16], entries.0[at + 17]]));
                if length == 0 {
                    break;
                }
                let name = &entries.0[at + 19..(at + length).min(read)];
                let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
                if let Some(tid) = core::str::from_utf8(name)
                    .ok()
                    .and_then(|name| name.parse().ok())
                {
                    f(tid);
                }
                at += length;
            }
        }
        // SAFETY: `fd` is ours.
        unsafe { libc::close(fd) };
    }

    /// Records the crashing thread, then signals every other thread but the calling one and
    /// records the registers of those that answer within 200 ms; they wait in the handler until
    /// [`resume`].
    pub fn pause(dump: &Dump<'_>, work: &mut Work) {
        let crashing = dump.fault.thread;
        work.push_thread(&Thread::new(crashing as u32, dump.registers));
        if !install() {
            return;
        }
        let me = current();
        // SAFETY: `getpid` has no preconditions.
        let pid = unsafe { libc::getpid() };
        HOLD.store(true, Ordering::Release);
        let mut asked = 0;
        tasks(|tid| {
            let id = u64::from(tid.cast_unsigned());
            if id == crashing || id == me || asked == SLOTS.len() {
                return;
            }
            let slot = &SLOTS[asked];
            slot.tid.store(tid, Ordering::Release);
            slot.state.store(REQUESTED, Ordering::Release);
            // SAFETY: `tgkill` only sends a signal whose handler is installed.
            if unsafe { libc::tgkill(pid, tid, capture_signal()) } == 0 {
                asked += 1;
            } else {
                slot.state.store(IDLE, Ordering::Release);
                slot.tid.store(0, Ordering::Release);
            }
        });
        let slots = &SLOTS[..asked];
        let start = now_ns();
        let waiting = || {
            slots
                .iter()
                .any(|slot| matches!(slot.state.load(Ordering::Acquire), REQUESTED | WRITING))
        };
        while waiting() && now_ns() - start < ANSWER_NS {
            nap();
        }
        for slot in slots {
            // A thread that never answered (it blocks the signal, or is stopped) is left out.
            if slot
                .state
                .compare_exchange(REQUESTED, IDLE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                continue;
            }
            // WRITING lasts one register copy, unless the thread was preempted in it.
            let start = now_ns();
            while slot.state.load(Ordering::Acquire) == WRITING && now_ns() - start < ANSWER_NS {
                nap();
            }
            if slot.state.load(Ordering::Acquire) == CAPTURED {
                let tid = slot.tid.load(Ordering::Relaxed).cast_unsigned();
                // SAFETY: CAPTURED: the handler finished writing and no longer touches it.
                let registers = unsafe { *slot.registers.get() };
                work.push_thread(&Thread::new(tid, &registers));
            }
        }
    }

    /// Lets the captured threads return from their handlers and frees the slots.
    pub fn resume(_work: &mut Work) {
        HOLD.store(false, Ordering::Release);
        for slot in &SLOTS {
            slot.state.store(IDLE, Ordering::Release);
            slot.tid.store(0, Ordering::Release);
        }
    }

    /// Finds the end of the `/proc/self/maps` mapping holding each thread's stack pointer.
    pub fn regions(threads: &mut [Thread], buffer: &mut [u8]) {
        // SAFETY: the path is NUL-terminated.
        let fd = unsafe {
            libc::open(
                c"/proc/self/maps".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return;
        }
        let mut line = |line: &[u8]| {
            let mut bounds = line
                .split(|&byte| byte == b' ')
                .next()
                .unwrap_or_default()
                .split(|&byte| byte == b'-')
                .map(|hex| {
                    core::str::from_utf8(hex)
                        .ok()
                        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                });
            if let (Some(Some(start)), Some(Some(end))) = (bounds.next(), bounds.next()) {
                for thread in threads.iter_mut() {
                    if (start..end).contains(&thread.registers.sp) {
                        thread.region_end = Some(end);
                    }
                }
            }
        };
        let mut filled = 0;
        loop {
            // SAFETY: the tail of `buffer` is writable.
            let read = unsafe {
                libc::read(
                    fd,
                    buffer[filled..].as_mut_ptr().cast(),
                    buffer.len() - filled,
                )
            };
            let Ok(read @ 1..) = usize::try_from(read) else {
                line(&buffer[..filled]);
                break;
            };
            filled += read;
            let mut used = 0;
            while let Some(end) = buffer[used..filled].iter().position(|&byte| byte == b'\n') {
                line(&buffer[used..used + end]);
                used += end + 1;
            }
            if used == 0 && filled == buffer.len() {
                used = filled; // a line longer than the buffer: a path, not a stack
            }
            buffer.copy_within(used..filled, 0);
            filled -= used;
        }
        // SAFETY: `fd` is ours.
        unsafe { libc::close(fd) };
    }
}

#[cfg(test)]
mod tests {
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicI32, AtomicI64, AtomicU64};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use super::*;

    static FD: AtomicI32 = AtomicI32::new(-1);
    static WRITTEN: AtomicI64 = AtomicI64::new(0);
    static PC: AtomicU64 = AtomicU64::new(0);
    static SP: AtomicU64 = AtomicU64::new(0);
    static THREAD: AtomicU64 = AtomicU64::new(0);

    extern "C" fn on_signal(signal: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
        // SAFETY: the kernel's `ucontext_t` for an SA_SIGINFO handler.
        let registers = unsafe { Registers::from_ucontext(context) };
        let fault = Fault {
            signal,
            // SAFETY: the kernel's `siginfo_t`.
            code: unsafe { (*info).si_code },
            address: 0,
            thread: threads::current(),
        };
        let dump = Dump {
            fault: &fault,
            registers: &registers,
            memory: &[],
        };
        let written = write(FD.load(Ordering::SeqCst), &dump);
        PC.store(registers.pc, Ordering::SeqCst);
        SP.store(registers.sp, Ordering::SeqCst);
        THREAD.store(fault.thread, Ordering::SeqCst);
        WRITTEN.store(
            written.map_or_else(|errno| -i64::from(errno), |n| n as i64),
            Ordering::SeqCst,
        );
    }

    /// Writes a dump from a signal handler on this thread into `path`; its size.
    fn dump_to(path: &std::path::Path) -> i64 {
        let file = std::fs::File::create(path).unwrap();
        FD.store(file.as_raw_fd(), Ordering::SeqCst);
        // SAFETY: plain C storage, filled in below.
        let mut action: libc::sigaction = unsafe { core::mem::zeroed() };
        action.sa_sigaction =
            on_signal as extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) as usize;
        action.sa_flags = libc::SA_SIGINFO;
        // SAFETY: plain C storage for the replaced disposition.
        let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
        // SAFETY: installs and later restores a handler for SIGUSR2, which no test uses
        // otherwise; `raise` runs it on this thread before returning.
        unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &raw const action, &raw mut old),
                0
            );
            libc::raise(libc::SIGUSR2);
            libc::sigaction(libc::SIGUSR2, &raw const old, core::ptr::null_mut());
        }
        WRITTEN.load(Ordering::SeqCst)
    }

    /// A parsed dump file.
    struct File(Vec<u8>);

    impl File {
        fn u32(&self, at: u32) -> u32 {
            u32::from_le_bytes(*self.0[at as usize..].first_chunk().unwrap())
        }

        fn u64(&self, at: u32) -> u64 {
            u64::from_le_bytes(*self.0[at as usize..].first_chunk().unwrap())
        }

        /// The stream of `kind`: its offset and size.
        fn stream(&self, kind: u32) -> (u32, u32) {
            let directory = self.u32(12);
            (0..self.u32(8))
                .map(|index| directory + index * 12)
                .find(|&entry| self.u32(entry) == kind)
                .map_or_else(
                    || panic!("no stream {kind:#x}"),
                    |entry| (self.u32(entry + 8), self.u32(entry + 4)),
                )
        }

        fn string(&self, at: u32) -> String {
            let len = self.u32(at) as usize;
            let bytes = &self.0[at as usize + 4..at as usize + 4 + len];
            let units = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&unit| u16::from_le_bytes(unit));
            char::decode_utf16(units).map(Result::unwrap).collect()
        }

        /// The memory list's (start, len, rva) entries.
        fn memory(&self) -> Vec<(u64, u64, u32)> {
            let (at, _) = self.stream(MEMORY_LIST_STREAM);
            (0..self.u32(at))
                .map(|index| at + 4 + index * 16)
                .map(|entry| {
                    (
                        self.u64(entry),
                        u64::from(self.u32(entry + 8)),
                        self.u32(entry + 12),
                    )
                })
                .collect()
        }

        /// The thread list's (id, stack start, stack len, context rva) entries.
        fn threads(&self) -> Vec<(u32, u64, u64, u32)> {
            let (at, _) = self.stream(THREAD_LIST_STREAM);
            (0..self.u32(at))
                .map(|index| at + 4 + index * 48)
                .map(|entry| {
                    let stack = (self.u64(entry + 24), u64::from(self.u32(entry + 32)));
                    (self.u32(entry), stack.0, stack.1, self.u32(entry + 44))
                })
                .collect()
        }
    }

    #[test]
    fn writes_threads_stacks_and_modules() {
        static PARKED: AtomicU64 = AtomicU64::new(0);
        static DONE: AtomicBool = AtomicBool::new(false);
        let parked = std::thread::spawn(|| {
            PARKED.store(threads::current(), Ordering::SeqCst);
            while !DONE.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        while PARKED.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let path =
            std::env::temp_dir().join(format!("x2-minidump-test-{}.dmp", std::process::id()));
        let written = dump_to(&path);
        DONE.store(true, Ordering::SeqCst);
        parked.join().unwrap();
        let file = File(std::fs::read(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert!(written > 0, "errno {}", -written);
        assert_eq!(file.0.len() as i64, written);

        assert_eq!(file.u32(0), SIGNATURE);
        assert_eq!(file.u32(4) & 0xffff, VERSION);
        assert_eq!(file.u32(8) as usize, STREAMS);

        let memory = file.memory();
        assert!(memory.is_sorted_by(|a, b| a.0 + a.1 <= b.0));
        for &(_, len, rva) in &memory {
            assert!(u64::from(rva) + len <= file.0.len() as u64);
        }
        let covered = |address: u64| {
            memory
                .iter()
                .any(|&(start, len, _)| (start..start + len).contains(&address))
        };

        let threads = file.threads();
        let crashing = THREAD.load(Ordering::SeqCst) as u32;
        let sp = SP.load(Ordering::SeqCst);
        let &(_, start, len, context) = threads.iter().find(|thread| thread.0 == crashing).unwrap();
        let pc_at = if cfg!(target_arch = "aarch64") {
            264
        } else {
            248
        };
        assert_eq!(file.u64(context + pc_at), PC.load(Ordering::SeqCst));
        assert!(
            (start..start + len).contains(&sp),
            "{start:#x}+{len:#x} {sp:#x}"
        );
        assert!(covered(sp));
        let parked = PARKED.load(Ordering::SeqCst) as u32;
        let &(_, start, len, _) = threads.iter().find(|thread| thread.0 == parked).unwrap();
        assert!(len > 0 && covered(start));

        let (exception, _) = file.stream(EXCEPTION_STREAM);
        assert_eq!(file.u32(exception), crashing);
        assert_eq!(file.u32(exception + 164), context);

        let (system, _) = file.stream(SYSTEM_INFO_STREAM);
        assert_eq!(file.u32(system) & 0xffff, u32::from(ARCHITECTURE));
        assert_eq!(file.u32(system + 20), PLATFORM);
        assert!(!file.string(file.u32(system + 24)).is_empty());

        let (modules, _) = file.stream(MODULE_LIST_STREAM);
        assert!(file.u32(modules) > 1);
        let main = modules + 4;
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let name = std::path::PathBuf::from(file.string(file.u32(main + 20)));
        assert_eq!(name.canonicalize().unwrap(), exe);
        let (base, size) = (file.u64(main), u64::from(file.u32(main + 8)));
        let function =
            (write as fn(c_int, &Dump<'_>) -> Result<u64, i32> as *const ()).addr() as u64;
        assert!((base..base + size).contains(&function));
        let (record_len, record) = (file.u32(main + 76), file.u32(main + 80));
        let record = &file.0[record as usize..(record + record_len) as usize];
        let id = if cfg!(target_os = "macos") {
            assert_eq!(&record[..4], b"RSDS");
            &record[4..20]
        } else {
            assert_eq!(&record[..4], b"BpEL");
            &record[4..]
        };
        assert!(id.iter().any(|&byte| byte != 0));
    }
}
