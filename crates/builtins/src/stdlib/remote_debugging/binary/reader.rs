//! The decoder of `BinaryReader` (`binary_io_reader.c`): the mapped file, its header,
//! footer, statistics trailer and tables, and per-thread stack reconstruction.

use core::cell::{Cell, RefCell};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use super::format::{self, Failure, FrameEntry, NO_LOCATION};

/// A read-only private mapping of a whole file (`mmap`).
pub(super) struct Mapping {
    address: *mut u8,
    length: usize,
}

impl Mapping {
    /// Maps `file` of `length` bytes, with CPython's access hints.
    fn new(file: &File, length: usize) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let flags = libc::MAP_PRIVATE | libc::MAP_POPULATE;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MAP_PRIVATE;
        // SAFETY: a fresh read-only mapping of an open descriptor.
        let address = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                length,
                libc::PROT_READ,
                flags,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: hints on the mapping just made; failures are harmless.
        unsafe {
            libc::madvise(address, length, libc::MADV_SEQUENTIAL);
            libc::madvise(address, length, libc::MADV_WILLNEED);
            #[cfg(target_os = "linux")]
            if length >= 32 * 1024 * 1024 {
                libc::madvise(address, length, libc::MADV_HUGEPAGE);
            }
        }
        #[cfg(target_os = "linux")]
        // SAFETY: hints on an open descriptor; failures are harmless.
        unsafe {
            libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
            if length > 64 * 1024 * 1024 {
                libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED);
            }
        }
        Ok(Self {
            address: address.cast(),
            length,
        })
    }

    /// The file's bytes.
    pub(super) const fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is readable for `length` bytes while `self` lives.
        unsafe { core::slice::from_raw_parts(self.address, self.length) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping is live and unmapped once.
        unsafe { libc::munmap(self.address.cast(), self.length) };
    }
}

/// `BinaryReaderStats`.
#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub(super) repeat_records: u64,
    pub(super) repeat_samples: u64,
    pub(super) full_records: u64,
    pub(super) suffix_records: u64,
    pub(super) pop_push_records: u64,
    pub(super) total_samples: u64,
    pub(super) stack_reconstructions: u64,
}

/// `ReaderThreadState`: one thread's reconstructed stack.
pub(super) struct ThreadState {
    pub(super) thread_id: u64,
    pub(super) interpreter_id: u32,
    pub(super) prev_timestamp: u64,
    /// Frame indices, innermost first; never longer than `MAX_STACK_DEPTH`.
    pub(super) stack: Vec<u32>,
}

/// `BinaryReader` after `binary_reader_open`; the string table lives with the Python object.
pub(super) struct Reader {
    mapping: Mapping,
    decompressed: Option<Vec<u8>>,
    pub(super) python_version: [u8; 3],
    needs_swap: bool,
    pub(super) start_time_us: u64,
    pub(super) sample_interval_us: u64,
    pub(super) sample_count: u64,
    pub(super) thread_count: u32,
    pub(super) duration: Option<f64>,
    pub(super) sample_rate: Option<f64>,
    pub(super) error_rate: f64,
    pub(super) missed_samples: f64,
    pub(super) stats_present: u32,
    string_table: usize,
    frame_table: usize,
    pub(super) compression: i32,
    pub(super) mode: i32,
    pub(super) capture_features: i32,
    pub(super) strings_count: u32,
    pub(super) frames: Vec<FrameEntry>,
    pub(super) frames_count: u32,
    pub(super) threads: RefCell<Vec<ThreadState>>,
    pub(super) stats: Cell<Stats>,
}

fn value(message: impl Into<String>) -> Failure {
    Failure::Value(message.into())
}

/// `reader_validate_count`.
pub(super) fn validate_count(
    what: &str,
    count: u32,
    available: usize,
    entry: usize,
) -> Result<(), Failure> {
    let most = available / entry;
    if count as usize > most {
        return Err(value(format!(
            "Invalid {what} count {count} exceeds maximum possible {most}"
        )));
    }
    Ok(())
}

impl Reader {
    /// `binary_reader_open` after `fopen`: maps and parses everything but the strings.
    pub(super) fn open(file: &File) -> Result<Self, Failure> {
        let size = file.metadata()?.len();
        let size = usize::try_from(size)
            .map_err(|_| Failure::Overflow("File is too large to map".to_owned()))?;
        if size == 0 {
            return Err(value("File too small for header"));
        }
        let mapping = Mapping::new(file, size)?;
        let mut reader = Self {
            mapping,
            decompressed: None,
            python_version: [0; 3],
            needs_swap: false,
            start_time_us: 0,
            sample_interval_us: 0,
            sample_count: 0,
            thread_count: 0,
            duration: None,
            sample_rate: None,
            error_rate: 0.0,
            missed_samples: 0.0,
            stats_present: 0,
            string_table: 0,
            frame_table: 0,
            compression: 0,
            mode: -1,
            capture_features: -1,
            strings_count: 0,
            frames: Vec::new(),
            frames_count: 0,
            threads: RefCell::new(Vec::new()),
            stats: Cell::new(Stats::default()),
        };
        reader.parse()?;
        Ok(reader)
    }

    fn u32_at(&self, offset: usize) -> u32 {
        let bytes = self.mapping.bytes()[offset..offset + 4]
            .try_into()
            .expect("four bytes");
        let raw = u32::from_ne_bytes(bytes);
        if self.needs_swap {
            raw.swap_bytes()
        } else {
            raw
        }
    }

    fn u64_at(&self, offset: usize) -> u64 {
        let bytes = self.mapping.bytes()[offset..offset + 8]
            .try_into()
            .expect("eight bytes");
        let raw = u64::from_ne_bytes(bytes);
        if self.needs_swap {
            raw.swap_bytes()
        } else {
            raw
        }
    }

    fn f64_at(&self, offset: usize) -> f64 {
        f64::from_bits(self.u64_at(offset))
    }

    fn parse(&mut self) -> Result<(), Failure> {
        let size = self.mapping.length;
        self.parse_header()?;
        self.strings_count = self.u32_at(size - format::FOOTER_SIZE);
        self.frames_count = self.u32_at(size - format::FOOTER_SIZE + 4);
        self.parse_profile_stats()?;
        let string_table = self.u64_at(format::HDR_STR_TABLE);
        let frame_table = self.u64_at(format::HDR_FRAME_TABLE);
        if string_table > size as u64 {
            return Err(value(format!(
                "Invalid string table offset: {string_table} exceeds file size {size}"
            )));
        }
        if frame_table > size as u64 {
            return Err(value(format!(
                "Invalid frame table offset: {frame_table} exceeds file size {size}"
            )));
        }
        if string_table < format::HEADER_PLACEHOLDER_SIZE as u64 {
            return Err(value(format!(
                "Invalid string table offset: {string_table} is before data section"
            )));
        }
        if frame_table < format::HEADER_PLACEHOLDER_SIZE as u64 {
            return Err(value(format!(
                "Invalid frame table offset: {frame_table} is before data section"
            )));
        }
        if string_table > frame_table {
            return Err(value(format!(
                "Invalid table offsets: string table ({string_table}) is after frame table \
                 ({frame_table})"
            )));
        }
        self.string_table = string_table as usize;
        self.frame_table = frame_table as usize;
        if self.compression == format::COMPRESSION_ZSTD {
            let compressed =
                &self.mapping.bytes()[format::HEADER_PLACEHOLDER_SIZE..self.string_table];
            self.decompressed = Some(super::zstd::decompress(compressed)?);
        }
        validate_count(
            "string",
            self.strings_count,
            size - self.string_table,
            format::MIN_STRING_ENTRY,
        )?;
        self.strings()?;
        self.parse_frame_table()
    }

    /// `reader_parse_header`.
    fn parse_header(&mut self) -> Result<(), Failure> {
        let data = self.mapping.bytes();
        if data.len() < format::HEADER_PLACEHOLDER_SIZE {
            return Err(value("File too small for header"));
        }
        let magic = u32::from_ne_bytes(data[0..4].try_into().expect("four bytes"));
        let mut version = u32::from_ne_bytes(data[4..8].try_into().expect("four bytes"));
        if magic == format::MAGIC_SWAPPED {
            self.needs_swap = true;
            version = version.swap_bytes();
        } else if magic != format::MAGIC {
            return Err(value(format!("Invalid magic number: {magic:#010x}")));
        }
        let python: [u8; 3] = data[format::HDR_PY_VERSION..][..3]
            .try_into()
            .expect("three bytes");
        if version != format::VERSION {
            let [major, minor, micro] = format::PYTHON_VERSION;
            return Err(value(if version > format::VERSION {
                format!(
                    "Binary file was created with Python {}.{}.{} (format version {version}), \
                     but this is Python {major}.{minor}.{micro} (format version {})",
                    python[0],
                    python[1],
                    python[2],
                    format::VERSION
                )
            } else {
                format!(
                    "Unsupported format version {version} (this reader supports version {})",
                    format::VERSION
                )
            }));
        }
        self.python_version = python;
        self.start_time_us = self.u64_at(format::HDR_START_TIME);
        self.sample_interval_us = self.u64_at(format::HDR_INTERVAL);
        self.sample_count = self.u64_at(format::HDR_SAMPLES);
        self.thread_count = self.u32_at(format::HDR_THREADS);
        self.compression = self.u32_at(format::HDR_COMPRESSION).cast_signed();
        let config = self.u32_at(format::HDR_CONFIG);
        let mode = config & format::CONFIG_MODE_MASK;
        if mode > format::MODE_EXCEPTION.cast_unsigned() + 1 {
            return Err(value(format!("Invalid profiling mode in header: {mode}")));
        }
        self.mode = mode.cast_signed() - 1;
        self.capture_features = if config & format::CONFIG_FEATURES_KNOWN != 0 {
            ((config >> format::CONFIG_FEATURES_SHIFT) & format::FEATURE_MASK).cast_signed()
        } else {
            -1
        };
        Ok(())
    }

    /// `reader_parse_profile_stats`.
    fn parse_profile_stats(&mut self) -> Result<(), Failure> {
        let size = self.mapping.length;
        if size < format::FOOTER_SIZE + format::STATS_V1_SIZE {
            return Ok(());
        }
        let end = size - format::FOOTER_SIZE;
        let tail = end - 16;
        if self.mapping.bytes()[tail..tail + 8] != *format::STATS_MAGIC {
            return Ok(());
        }
        let version = self.u32_at(tail + 8);
        let length = self.u32_at(tail + 12) as usize;
        if length < format::STATS_V1_SIZE || length > end {
            return Err(value("Invalid profiling statistics size"));
        }
        if version != format::STATS_VERSION {
            return Ok(());
        }
        let trailer = end - length;
        let duration = self.f64_at(trailer);
        let sample_rate = self.f64_at(trailer + 8);
        if !duration.is_finite() || duration < 0.0 || !sample_rate.is_finite() || sample_rate < 0.0
        {
            return Err(value("Invalid profiling statistics values"));
        }
        self.duration = Some(duration);
        self.sample_rate = Some(sample_rate);
        if length >= format::STATS_SIZE {
            let error_rate = self.f64_at(trailer + format::STATS_ERROR_RATE);
            let missed = self.f64_at(trailer + format::STATS_MISSED_SAMPLES);
            let present = self.u32_at(trailer + format::STATS_PRESENT);
            self.error_rate = error_rate;
            self.missed_samples = missed;
            if (present & format::STATS_HAS_ERROR_RATE != 0
                && (!error_rate.is_finite() || error_rate < 0.0))
                || (present & format::STATS_HAS_MISSED != 0 && !missed.is_finite())
            {
                return Err(value("Invalid profiling statistics values"));
            }
            self.stats_present = present;
        }
        Ok(())
    }

    /// The UTF-8 strings of the string table (`reader_parse_string_table`).
    pub(super) fn strings(&self) -> Result<Vec<&[u8]>, Failure> {
        let data = self.mapping.bytes();
        let size = data.len();
        let mut offset = self.string_table;
        let mut strings = Vec::with_capacity(self.strings_count as usize);
        for _ in 0..self.strings_count {
            let length = format::varint_u32(data, &mut offset, size)
                .ok_or_else(|| value("Malformed varint in string table"))?
                as usize;
            if offset > size || length > size - offset {
                return Err(value("String table overflow"));
            }
            strings.push(&data[offset..offset + length]);
            offset += length;
        }
        Ok(strings)
    }

    /// `reader_parse_frame_table`.
    fn parse_frame_table(&mut self) -> Result<(), Failure> {
        let size = self.mapping.length;
        validate_count(
            "frame",
            self.frames_count,
            size - self.frame_table,
            format::MIN_FRAME_ENTRY,
        )?;
        let data = self.mapping.bytes();
        let mut frames = Vec::with_capacity(self.frames_count as usize);
        let mut offset = self.frame_table;
        let field = |offset: &mut usize, what: &str| {
            format::varint_i32(data, offset, size)
                .ok_or_else(|| value(format!("Malformed varint in frame table ({what})")))
        };
        for _ in 0..self.frames_count {
            let filename = format::varint_u32(data, &mut offset, size)
                .ok_or_else(|| value("Malformed varint in frame table (filename)"))?;
            let funcname = format::varint_u32(data, &mut offset, size)
                .ok_or_else(|| value("Malformed varint in frame table (funcname)"))?;
            let lineno = field(&mut offset, "lineno")?;
            let end_line = field(&mut offset, "end_lineno_delta")?;
            let end_lineno = if lineno == NO_LOCATION {
                NO_LOCATION
            } else {
                lineno.wrapping_add(end_line)
            };
            let column = field(&mut offset, "column")?;
            let end_col = field(&mut offset, "end_column_delta")?;
            let end_column = if column == NO_LOCATION {
                NO_LOCATION
            } else {
                column.wrapping_add(end_col)
            };
            let Some(&opcode) = data.get(offset) else {
                return Err(value("Unexpected end of frame table (opcode)"));
            };
            offset += 1;
            frames.push(FrameEntry {
                filename,
                funcname,
                lineno,
                end_lineno,
                column,
                end_column,
                opcode,
            });
        }
        self.frames = frames;
        Ok(())
    }

    /// The sample records.
    pub(super) fn samples(&self) -> &[u8] {
        match &self.decompressed {
            Some(data) => data,
            None => &self.mapping.bytes()[format::HEADER_PLACEHOLDER_SIZE..self.string_table],
        }
    }

    /// The thread id and interpreter id of the record at `offset`.
    pub(super) fn sample_ids(&self, offset: usize) -> (u64, u32) {
        let data = self.samples();
        let thread = u64::from_ne_bytes(data[offset..offset + 8].try_into().expect("eight bytes"));
        let interpreter = u32::from_ne_bytes(
            data[offset + 8..offset + 12]
                .try_into()
                .expect("four bytes"),
        );
        if self.needs_swap {
            (thread.swap_bytes(), interpreter.swap_bytes())
        } else {
            (thread, interpreter)
        }
    }

    /// `reader_get_or_create_thread_state`: the thread's index.
    pub(super) fn thread_state(
        &self,
        thread_id: u64,
        interpreter_id: u32,
    ) -> Result<usize, Failure> {
        let mut threads = self.threads.borrow_mut();
        if let Some(index) = threads.iter().position(|state| {
            state.thread_id == thread_id && state.interpreter_id == interpreter_id
        }) {
            return Ok(index);
        }
        if threads.len() >= self.thread_count as usize {
            return Err(value(format!(
                "Invalid thread count: sample data contains more unique threads than declared \
                 in header (declared {}, found at least {})",
                self.thread_count,
                threads.len() + 1
            )));
        }
        threads.push(ThreadState {
            thread_id,
            interpreter_id,
            prev_timestamp: self.start_time_us,
            stack: Vec::with_capacity(format::MAX_STACK_DEPTH),
        });
        Ok(threads.len() - 1)
    }

    /// Updates the statistics.
    pub(super) fn count(&self, update: impl FnOnce(&mut Stats)) {
        let mut stats = self.stats.get();
        update(&mut stats);
        self.stats.set(stats);
    }
}

/// Decodes the stack of a `STACK_FULL`, `STACK_SUFFIX` or `STACK_POP_PUSH` record into
/// `stack` (`decode_stack_full`, `decode_stack_suffix`, `decode_stack_pop_push`).
pub(super) fn decode_stack(
    encoding: u8,
    stack: &mut Vec<u32>,
    data: &[u8],
    offset: &mut usize,
) -> Result<(), Failure> {
    let limit = data.len();
    let next = |offset: &mut usize| {
        format::varint_u32(data, offset, limit).ok_or_else(|| value(format::BAD_VARINT))
    };
    let capacity = format::MAX_STACK_DEPTH;
    if encoding == format::STACK_FULL {
        let depth = next(offset)?;
        if depth as usize > capacity {
            return Err(value(format!(
                "Stack depth {depth} exceeds capacity {capacity}"
            )));
        }
        stack.clear();
        for _ in 0..depth {
            stack.push(next(offset)?);
        }
        return Ok(());
    }
    let first = next(offset)? as usize;
    let push = next(offset)? as usize;
    let keep = if encoding == format::STACK_SUFFIX {
        if first > stack.len() {
            return Err(value(format!(
                "Shared count {first} exceeds current stack depth {}",
                stack.len()
            )));
        }
        first
    } else {
        stack.len().saturating_sub(first)
    };
    let depth = keep as u64 + push as u64;
    if depth > capacity as u64 {
        return Err(value(format!(
            "Final stack depth {depth} exceeds capacity {capacity}"
        )));
    }
    if encoding == format::STACK_SUFFIX && push == 0 {
        // CPython moves nothing then: the innermost `keep` frames stay.
        stack.truncate(keep);
        return Ok(());
    }
    let mut frames = [0; format::MAX_STACK_DEPTH];
    for frame in &mut frames[..push] {
        *frame = next(offset)?;
    }
    // The kept outer frames are the stack's last `keep`.
    stack.drain(..stack.len() - keep);
    stack.splice(0..0, frames[..push].iter().copied());
    Ok(())
}
