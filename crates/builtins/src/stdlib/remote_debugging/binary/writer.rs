//! The encoder of `BinaryWriter` (`binary_io_writer.c`): string and frame interning, stack
//! delta encoding with run-length repeats, and the tables, statistics trailer, footer and
//! header written by `finalize`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::fd::IntoRawFd;

use super::format::{self, Failure, FrameEntry, NO_LOCATION};
use super::zstd::Compressor;

/// `WRITE_BUFFER_SIZE`.
const WRITE_BUFFER_SIZE: usize = 512 * 1024;
/// `MAX_RLE_BUF_SIZE`: the pending repeat bytes of one thread.
const MAX_RLE_BUFFER: usize = 16 * 1024;
/// `MAX_RLE_ENTRY_SIZE`: one repeat entry, a delta varint and a status byte.
const MAX_RLE_ENTRY: usize = 11;

/// `BinaryWriterState`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    /// Accepting samples.
    Open,
    /// A format limit stopped a sample before any of it was written; still finalizable.
    LimitReached,
    /// A failure may have left a partial record; finalizing is refused.
    Broken,
}

/// `BinaryWriterStats`.
#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub(super) repeat_records: u64,
    pub(super) repeat_samples: u64,
    pub(super) full_records: u64,
    pub(super) suffix_records: u64,
    pub(super) pop_push_records: u64,
    pub(super) total_frames_written: u64,
    pub(super) frames_saved: u64,
    pub(super) bytes_written: u64,
}

/// Measured statistics stored before the footer (`binary_writer_set_stats`).
#[derive(Clone, Copy)]
pub(super) struct ProfileStats {
    pub(super) duration: f64,
    pub(super) sample_rate: f64,
    pub(super) error_rate: f64,
    pub(super) missed_samples: f64,
    pub(super) present: u32,
}

/// `ThreadEntry`: one thread's delta-encoding state.
struct ThreadEntry {
    thread_id: u64,
    interpreter_id: u32,
    prev_timestamp: u64,
    /// Frame indices of the previous stack, innermost first.
    prev_stack: Vec<u32>,
    /// Repeat entries waiting to be written as one record.
    pending: Vec<u8>,
    pending_samples: usize,
}

/// A frame of a sample before interning: its strings as UTF-8 and its location.
pub(super) struct RawFrame {
    pub(super) filename: Vec<u8>,
    pub(super) funcname: Vec<u8>,
    pub(super) lineno: i32,
    pub(super) end_lineno: i32,
    pub(super) column: i32,
    pub(super) end_column: i32,
    pub(super) opcode: u8,
}

/// `BinaryWriter`.
pub(super) struct Writer {
    file: Option<BufWriter<File>>,
    /// The file position (`ftello`).
    position: u64,
    pub(super) state: State,
    buffer: Vec<u8>,
    compression: i32,
    zstd: Option<Compressor>,
    start_time_us: u64,
    sample_interval_us: u64,
    pub(super) total_samples: u64,
    pub(super) profile_stats: Option<ProfileStats>,
    mode: i32,
    capture_features: i32,
    strings: Vec<Vec<u8>>,
    string_index: HashMap<Vec<u8>, u32>,
    frames: Vec<FrameEntry>,
    frame_index: HashMap<FrameEntry, u32>,
    threads: Vec<ThreadEntry>,
    pub(super) stats: Stats,
    /// Scratch space for one record.
    record: Vec<u8>,
}

fn limit(writer_state: &mut State, message: impl Into<String>) -> Failure {
    *writer_state = State::LimitReached;
    Failure::Overflow(message.into())
}

/// The longest common outer part of two stacks and the encoding to use (`compare_stacks`):
/// encoding, shared, popped, pushed.
fn compare_stacks(previous: &[u32], current: &[u32]) -> (u8, usize, usize, usize) {
    if previous == current {
        return (format::STACK_REPEAT, previous.len(), 0, 0);
    }
    let shared = previous
        .iter()
        .rev()
        .zip(current.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let pop = previous.len() - shared;
    let push = current.len() - shared;
    let encoding = if shared == 0 {
        format::STACK_FULL
    } else if pop == 0 && push > 0 {
        format::STACK_SUFFIX
    } else if (pop > 0 || push > 0) && shared >= current.len() / 2 {
        format::STACK_POP_PUSH
    } else {
        format::STACK_FULL
    };
    (encoding, shared, pop, push)
}

impl Writer {
    /// `binary_writer_create`: opens nothing; [`Writer::start`] takes the opened file.
    pub(super) fn new(
        sample_interval_us: u64,
        compression: i32,
        start_time_us: u64,
        mode: i32,
        capture_features: i32,
    ) -> Result<Self, Failure> {
        let zstd = if compression == format::COMPRESSION_ZSTD {
            if !super::zstd::available() {
                return Err(Failure::Runtime(
                    "zstd compression requested but not available (HAVE_ZSTD not defined)"
                        .to_owned(),
                ));
            }
            Some(Compressor::new()?)
        } else {
            None
        };
        Ok(Self {
            file: None,
            position: 0,
            state: State::Open,
            buffer: Vec::with_capacity(WRITE_BUFFER_SIZE),
            compression,
            zstd,
            start_time_us,
            sample_interval_us,
            total_samples: 0,
            profile_stats: None,
            mode,
            capture_features,
            strings: Vec::new(),
            string_index: HashMap::new(),
            frames: Vec::new(),
            frame_index: HashMap::new(),
            threads: Vec::new(),
            stats: Stats::default(),
            record: Vec::with_capacity(64),
        })
    }

    /// Takes the opened output and writes the header placeholder.
    pub(super) fn start(&mut self, file: File) -> Result<(), Failure> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: a hint on an open descriptor; failure is harmless.
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        }
        self.file = Some(BufWriter::new(file));
        self.write_file(&[0; format::HEADER_PLACEHOLDER_SIZE])
    }

    /// `fwrite_checked_allow_threads`.
    fn write_file(&mut self, data: &[u8]) -> Result<(), Failure> {
        let file = self.file.as_mut().ok_or_else(closed_file)?;
        file.write_all(data)?;
        self.position += data.len() as u64;
        Ok(())
    }

    /// `writer_flush_buffer`.
    fn flush_buffer(&mut self) -> Result<(), Failure> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let buffer = core::mem::take(&mut self.buffer);
        let result = if let Some(mut zstd) = self.zstd.take() {
            let result = zstd.compress(&buffer, &mut |chunk| self.write_file(chunk));
            self.zstd = Some(zstd);
            result
        } else {
            self.write_file(&buffer)
        };
        self.buffer = buffer;
        result?;
        self.buffer.clear();
        Ok(())
    }

    /// `writer_write_bytes`.
    fn write_bytes(&mut self, mut data: &[u8]) -> Result<(), Failure> {
        let size = data.len();
        while !data.is_empty() {
            let space = WRITE_BUFFER_SIZE - self.buffer.len();
            let (now, rest) = data.split_at(space.min(data.len()));
            self.buffer.extend_from_slice(now);
            data = rest;
            if self.buffer.len() == WRITE_BUFFER_SIZE {
                self.flush_buffer()?;
            }
        }
        self.stats.bytes_written += size as u64;
        Ok(())
    }

    /// Writes [`Writer::record`] through the buffer.
    fn write_record(&mut self) -> Result<(), Failure> {
        let record = core::mem::take(&mut self.record);
        let result = self.write_bytes(&record);
        self.record = record;
        self.record.clear();
        result
    }

    /// Checks the sample count before a thread's sample (`process_thread_sample`).
    pub(super) fn check_sample_limit(&mut self) -> Result<(), Failure> {
        if self.total_samples == u64::MAX {
            return Err(limit(&mut self.state, "too many samples for binary format"));
        }
        Ok(())
    }

    /// `writer_get_or_create_thread_entry`: the thread's index.
    pub(super) fn thread_entry(
        &mut self,
        thread_id: u64,
        interpreter_id: u32,
    ) -> Result<usize, Failure> {
        if let Some(index) = self.threads.iter().position(|entry| {
            entry.thread_id == thread_id && entry.interpreter_id == interpreter_id
        }) {
            return Ok(index);
        }
        if u32::try_from(self.threads.len()).is_ok_and(|count| count == u32::MAX) {
            return Err(limit(&mut self.state, "too many threads for binary format"));
        }
        self.threads.push(ThreadEntry {
            thread_id,
            interpreter_id,
            prev_timestamp: self.start_time_us,
            prev_stack: Vec::with_capacity(format::MAX_STACK_DEPTH),
            pending: Vec::new(),
            pending_samples: 0,
        });
        Ok(self.threads.len() - 1)
    }

    /// `writer_intern_string`.
    fn intern_string(&mut self, text: &[u8]) -> Result<u32, Failure> {
        if let Some(&index) = self.string_index.get(text) {
            return Ok(index);
        }
        let Some(index) = u32::try_from(self.strings.len())
            .ok()
            .filter(|&index| index != u32::MAX)
        else {
            return Err(limit(&mut self.state, "too many strings for binary format"));
        };
        if u32::try_from(text.len()).is_err() {
            return Err(limit(
                &mut self.state,
                format!(
                    "string length {} exceeds binary format maximum {}",
                    text.len(),
                    u32::MAX
                ),
            ));
        }
        self.string_index.insert(text.to_vec(), index);
        self.strings.push(text.to_vec());
        Ok(index)
    }

    /// `writer_intern_frame`.
    fn intern_frame(&mut self, entry: FrameEntry) -> Result<u32, Failure> {
        if let Some(&index) = self.frame_index.get(&entry) {
            return Ok(index);
        }
        let Some(index) = u32::try_from(self.frames.len())
            .ok()
            .filter(|&index| index != u32::MAX)
        else {
            return Err(limit(&mut self.state, "too many frames for binary format"));
        };
        self.frames.push(entry);
        self.frame_index.insert(entry, index);
        Ok(index)
    }

    /// Interns one frame of `build_frame_stack`: its file name, function name, then itself.
    pub(super) fn intern(&mut self, frame: &RawFrame) -> Result<u32, Failure> {
        let filename = self.intern_string(&frame.filename)?;
        let funcname = self.intern_string(&frame.funcname)?;
        self.intern_frame(FrameEntry {
            filename,
            funcname,
            lineno: frame.lineno,
            end_lineno: frame.end_lineno,
            column: frame.column,
            end_column: frame.end_column,
            opcode: frame.opcode,
        })
    }

    /// Starts a record with the sample header: thread id, interpreter id, encoding.
    fn record_header(&mut self, thread: usize, encoding: u8) {
        let entry = &self.threads[thread];
        self.record
            .extend_from_slice(&entry.thread_id.to_ne_bytes());
        self.record
            .extend_from_slice(&entry.interpreter_id.to_ne_bytes());
        self.record.push(encoding);
    }

    /// `flush_pending_rle`.
    fn flush_pending(&mut self, thread: usize) -> Result<(), Failure> {
        let samples = self.threads[thread].pending_samples;
        if samples == 0 {
            return Ok(());
        }
        self.record_header(thread, format::STACK_REPEAT);
        format::put_varint(&mut self.record, samples as u32 as u64);
        self.write_record()?;
        let pending = core::mem::take(&mut self.threads[thread].pending);
        let result = self.write_bytes(&pending);
        let entry = &mut self.threads[thread];
        entry.pending = pending;
        result?;
        self.stats.repeat_records += 1;
        self.stats.repeat_samples += samples as u64;
        self.stats.frames_saved += (samples * entry.prev_stack.len()) as u64;
        entry.pending.clear();
        entry.pending_samples = 0;
        Ok(())
    }

    /// The rest of `process_thread_sample` once the stack is interned.
    pub(super) fn add_sample(
        &mut self,
        thread: usize,
        timestamp_us: u64,
        status: u8,
        stack: &[u32],
    ) -> Result<(), Failure> {
        let delta = timestamp_us.wrapping_sub(self.threads[thread].prev_timestamp);
        let (encoding, shared, pop, push) = compare_stacks(&self.threads[thread].prev_stack, stack);
        if encoding == format::STACK_REPEAT {
            if self.threads[thread].pending.len() + MAX_RLE_ENTRY > MAX_RLE_BUFFER {
                self.flush_pending(thread)?;
            }
            let entry = &mut self.threads[thread];
            format::put_varint(&mut entry.pending, delta);
            entry.pending.push(status);
            entry.pending_samples += 1;
        } else {
            self.flush_pending(thread)?;
            self.write_encoded(thread, delta, status, encoding, stack, (shared, pop, push))?;
            let entry = &mut self.threads[thread];
            entry.prev_stack.clear();
            entry.prev_stack.extend_from_slice(stack);
        }
        self.threads[thread].prev_timestamp = timestamp_us;
        self.total_samples += 1;
        Ok(())
    }

    /// `write_sample_with_encoding`.
    fn write_encoded(
        &mut self,
        thread: usize,
        delta: u64,
        status: u8,
        encoding: u8,
        stack: &[u32],
        (shared, pop, push): (usize, usize, usize),
    ) -> Result<(), Failure> {
        self.record_header(thread, encoding);
        format::put_varint(&mut self.record, delta);
        self.record.push(status);
        self.write_record()?;
        let written = if encoding == format::STACK_FULL {
            format::put_varint(&mut self.record, stack.len() as u64);
            for &frame in stack {
                format::put_varint(&mut self.record, u64::from(frame));
            }
            self.stats.full_records += 1;
            stack.len()
        } else {
            let first = if encoding == format::STACK_SUFFIX {
                shared
            } else {
                pop
            };
            format::put_varint(&mut self.record, first as u32 as u64);
            format::put_varint(&mut self.record, push as u32 as u64);
            for &frame in &stack[..push] {
                format::put_varint(&mut self.record, u64::from(frame));
            }
            if encoding == format::STACK_SUFFIX {
                self.stats.suffix_records += 1;
            } else {
                self.stats.pop_push_records += 1;
            }
            self.stats.frames_saved += shared as u64;
            push
        };
        self.write_record()?;
        self.stats.total_frames_written += written as u64;
        Ok(())
    }

    /// `binary_writer_finalize`.
    pub(super) fn finalize(&mut self) -> Result<(), Failure> {
        for thread in 0..self.threads.len() {
            self.flush_pending(thread)?;
        }
        self.flush_buffer()?;
        if let Some(mut zstd) = self.zstd.take() {
            let result = zstd.finish(&mut |chunk| self.write_file(chunk));
            self.zstd = Some(zstd);
            result?;
        }
        let string_table = self.position;
        let mut table = Vec::new();
        for index in 0..self.strings.len() {
            table.clear();
            format::put_varint(&mut table, self.strings[index].len() as u64);
            self.write_file(&table)?;
            let text = core::mem::take(&mut self.strings[index]);
            let result = self.write_file(&text);
            self.strings[index] = text;
            result?;
        }
        let frame_table = self.position;
        for index in 0..self.frames.len() {
            let entry = self.frames[index];
            table.clear();
            format::put_varint(&mut table, u64::from(entry.filename));
            format::put_varint(&mut table, u64::from(entry.funcname));
            format::put_signed(&mut table, entry.lineno);
            let end_line = if entry.lineno != NO_LOCATION && entry.end_lineno != NO_LOCATION {
                entry.end_lineno.wrapping_sub(entry.lineno)
            } else {
                0
            };
            format::put_signed(&mut table, end_line);
            format::put_signed(&mut table, entry.column);
            let end_column = if entry.column != NO_LOCATION && entry.end_column != NO_LOCATION {
                entry.end_column.wrapping_sub(entry.column)
            } else {
                0
            };
            format::put_signed(&mut table, end_column);
            table.push(entry.opcode);
            self.write_file(&table)?;
        }
        if let Some(stats) = self.profile_stats {
            self.write_file(&stats_trailer(stats))?;
        }
        let file_size = self.position + format::FOOTER_SIZE as u64;
        let mut footer = [0u8; format::FOOTER_SIZE];
        footer[0..4].copy_from_slice(&(self.strings.len() as u32).to_ne_bytes());
        footer[4..8].copy_from_slice(&(self.frames.len() as u32).to_ne_bytes());
        footer[8..16].copy_from_slice(&file_size.to_ne_bytes());
        self.write_file(&footer)?;
        let header = self.header(string_table, frame_table);
        let file = self.file.as_mut().ok_or_else(closed_file)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        let file = self.file.take().ok_or_else(closed_file)?;
        let file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
        let descriptor = file.into_raw_fd();
        // SAFETY: the descriptor was owned by `file` and is closed once.
        if unsafe { libc::close(descriptor) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// The file header written last.
    fn header(&self, string_table: u64, frame_table: u64) -> [u8; format::HEADER_SIZE] {
        let mut config = (self.mode + 1).cast_unsigned();
        if self.capture_features >= 0 {
            config |= format::CONFIG_FEATURES_KNOWN;
            config |= self.capture_features.cast_unsigned() << format::CONFIG_FEATURES_SHIFT;
        }
        let mut header = [0u8; format::HEADER_SIZE];
        header[0..4].copy_from_slice(&format::MAGIC.to_ne_bytes());
        header[format::HDR_VERSION..][..4].copy_from_slice(&format::VERSION.to_ne_bytes());
        header[format::HDR_PY_VERSION..][..3].copy_from_slice(&format::PYTHON_VERSION);
        header[format::HDR_START_TIME..][..8].copy_from_slice(&self.start_time_us.to_ne_bytes());
        header[format::HDR_INTERVAL..][..8].copy_from_slice(&self.sample_interval_us.to_ne_bytes());
        header[format::HDR_SAMPLES..][..8].copy_from_slice(&self.total_samples.to_ne_bytes());
        header[format::HDR_THREADS..][..4]
            .copy_from_slice(&(self.threads.len() as u32).to_ne_bytes());
        header[format::HDR_STR_TABLE..][..8].copy_from_slice(&string_table.to_ne_bytes());
        header[format::HDR_FRAME_TABLE..][..8].copy_from_slice(&frame_table.to_ne_bytes());
        header[format::HDR_COMPRESSION..][..4]
            .copy_from_slice(&self.compression.cast_unsigned().to_ne_bytes());
        header[format::HDR_CONFIG..][..4].copy_from_slice(&config.to_ne_bytes());
        header
    }
}

/// The statistics trailer: values, presence bits, magic, version and size.
fn stats_trailer(stats: ProfileStats) -> [u8; format::STATS_SIZE] {
    let mut trailer = [0u8; format::STATS_SIZE];
    trailer[0..8].copy_from_slice(&stats.duration.to_ne_bytes());
    trailer[8..16].copy_from_slice(&stats.sample_rate.to_ne_bytes());
    trailer[format::STATS_ERROR_RATE..][..8].copy_from_slice(&stats.error_rate.to_ne_bytes());
    trailer[format::STATS_MISSED_SAMPLES..][..8]
        .copy_from_slice(&stats.missed_samples.to_ne_bytes());
    trailer[format::STATS_PRESENT..][..4].copy_from_slice(&stats.present.to_ne_bytes());
    trailer[format::STATS_MAGIC_OFFSET..][..8].copy_from_slice(format::STATS_MAGIC);
    trailer[48..52].copy_from_slice(&format::STATS_VERSION.to_ne_bytes());
    trailer[52..56].copy_from_slice(&(format::STATS_SIZE as u32).to_ne_bytes());
    trailer
}

fn closed_file() -> Failure {
    Failure::Io(io::Error::from_raw_os_error(libc::EBADF))
}
