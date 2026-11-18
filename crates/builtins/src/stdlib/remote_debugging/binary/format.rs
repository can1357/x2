//! The layout of CPython 3.15's binary profile files (`binary_io.h`): constants, varints and
//! the failures the writer and reader report.

use std::io;

use abi::Value;
use objects::{Exc, Raised, Rt};

/// `BINARY_FORMAT_MAGIC`: "TACH" in native byte order.
pub(super) const MAGIC: u32 = 0x5441_4348;
/// `BINARY_FORMAT_MAGIC_SWAPPED`: the magic of a file written with the other byte order.
pub(super) const MAGIC_SWAPPED: u32 = 0x4843_4154;
/// `BINARY_FORMAT_VERSION`.
pub(super) const VERSION: u32 = 1;
/// The Python version written into headers (`PY_MAJOR_VERSION` and so on).
pub(super) const PYTHON_VERSION: [u8; 3] = [3, 15, 2];

/// `OPCODE_NONE`: no opcode captured.
pub(super) const OPCODE_NONE: u8 = 255;
/// `MAX_REAL_OPCODE`: the largest opcode a frame records.
pub(super) const MAX_REAL_OPCODE: i64 = 254;
/// `LOCATION_NOT_AVAILABLE`.
pub(super) const NO_LOCATION: i32 = -1;

/// Header offsets (`HDR_OFF_*`).
pub(super) const HDR_VERSION: usize = 4;
/// Offset of the three Python version bytes.
pub(super) const HDR_PY_VERSION: usize = 8;
/// Offset of the start time.
pub(super) const HDR_START_TIME: usize = 12;
/// Offset of the sampling interval.
pub(super) const HDR_INTERVAL: usize = 20;
/// Offset of the sample count.
pub(super) const HDR_SAMPLES: usize = 28;
/// Offset of the thread count.
pub(super) const HDR_THREADS: usize = 36;
/// Offset of the string table's file offset.
pub(super) const HDR_STR_TABLE: usize = 40;
/// Offset of the frame table's file offset.
pub(super) const HDR_FRAME_TABLE: usize = 48;
/// Offset of the compression type.
pub(super) const HDR_COMPRESSION: usize = 56;
/// Offset of the profiling configuration.
pub(super) const HDR_CONFIG: usize = 60;
/// `FILE_HEADER_SIZE`.
pub(super) const HEADER_SIZE: usize = 64;
/// `FILE_HEADER_PLACEHOLDER_SIZE`: where sample data starts.
pub(super) const HEADER_PLACEHOLDER_SIZE: usize = 64;

/// `SAMPLE_HEADER_FIXED_SIZE`: thread id, interpreter id, encoding.
pub(super) const SAMPLE_HEADER_SIZE: usize = 13;

/// `FILE_FOOTER_SIZE`.
pub(super) const FOOTER_SIZE: usize = 32;

/// `PROFILE_STATS_MAGIC`.
pub(super) const STATS_MAGIC: &[u8; 8] = b"TACHSTAT";
/// `PROFILE_STATS_VERSION`.
pub(super) const STATS_VERSION: u32 = 1;
/// `PST_OFF_ERROR_RATE`.
pub(super) const STATS_ERROR_RATE: usize = 16;
/// `PST_OFF_MISSED_SAMPLES`.
pub(super) const STATS_MISSED_SAMPLES: usize = 24;
/// `PST_OFF_PRESENT`.
pub(super) const STATS_PRESENT: usize = 32;
/// `PST_OFF_MAGIC`.
pub(super) const STATS_MAGIC_OFFSET: usize = 40;
/// `PROFILE_STATS_SIZE`.
pub(super) const STATS_SIZE: usize = 56;
/// `PROFILE_STATS_V1_SIZE`.
pub(super) const STATS_V1_SIZE: usize = 32;
/// `PROFILE_STATS_ERROR_RATE`: the error rate is present.
pub(super) const STATS_HAS_ERROR_RATE: u32 = 0x01;
/// `PROFILE_STATS_MISSED`: the missed-sample count is present.
pub(super) const STATS_HAS_MISSED: u32 = 0x02;

/// `MIN_STRING_ENTRY_SIZE`.
pub(super) const MIN_STRING_ENTRY: usize = 1;
/// `MIN_FRAME_ENTRY_SIZE`.
pub(super) const MIN_FRAME_ENTRY: usize = 7;

/// `COMPRESSION_ZSTD`.
pub(super) const COMPRESSION_ZSTD: i32 = 1;

/// `PROFILING_CONFIG_MODE_MASK`.
pub(super) const CONFIG_MODE_MASK: u32 = 0x7;
/// `PROFILING_CONFIG_FEATURES_KNOWN`.
pub(super) const CONFIG_FEATURES_KNOWN: u32 = 1 << 3;
/// `PROFILING_CONFIG_FEATURES_SHIFT`.
pub(super) const CONFIG_FEATURES_SHIFT: u32 = 4;
/// `PROFILING_FEATURE_MASK`.
pub(super) const FEATURE_MASK: u32 = 0x1F;
/// `PROFILING_MODE_EXCEPTION`, the largest profiling mode.
pub(super) const MODE_EXCEPTION: i32 = 4;

/// `STACK_REPEAT`: the previous stack again, for a run of samples.
pub(super) const STACK_REPEAT: u8 = 0x00;
/// `STACK_FULL`: a whole stack.
pub(super) const STACK_FULL: u8 = 0x01;
/// `STACK_SUFFIX`: new frames on top of the previous stack's outer frames.
pub(super) const STACK_SUFFIX: u8 = 0x02;
/// `STACK_POP_PUSH`: frames popped from the previous stack, new frames pushed.
pub(super) const STACK_POP_PUSH: u8 = 0x03;

/// `MAX_STACK_DEPTH`.
pub(super) const MAX_STACK_DEPTH: usize = 256;

/// One frame of the frame table (`FrameEntry`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FrameEntry {
    /// Index of the file name in the string table.
    pub(super) filename: u32,
    /// Index of the function name in the string table.
    pub(super) funcname: u32,
    /// First line, or -1.
    pub(super) lineno: i32,
    /// Last line, or -1.
    pub(super) end_lineno: i32,
    /// First column in UTF-8 bytes, or -1.
    pub(super) column: i32,
    /// End column in UTF-8 bytes, or -1.
    pub(super) end_column: i32,
    /// The opcode, or [`OPCODE_NONE`].
    pub(super) opcode: u8,
}

/// Appends the LEB128 encoding of `value` (`encode_varint_u64`).
pub(super) fn put_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        output.push((value & 0x7F) as u8 | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

/// Appends the zigzag varint of `value` (`encode_varint_i32`).
pub(super) fn put_signed(output: &mut Vec<u8>, value: i32) {
    let zigzag = (value.cast_unsigned() << 1) ^ (value >> 31).cast_unsigned();
    put_varint(output, u64::from(zigzag));
}

/// Decodes a LEB128 varint at `*offset` below `limit` (`decode_varint_u64`); the offset
/// advances only on success.
pub(super) fn varint(data: &[u8], offset: &mut usize, limit: usize) -> Option<u64> {
    let mut position = *offset;
    let mut result = 0u64;
    let mut shift = 0u32;
    while position < limit {
        let byte = data[position];
        position += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            *offset = position;
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

/// [`varint`] limited to 32 bits (`decode_varint_u32`).
pub(super) fn varint_u32(data: &[u8], offset: &mut usize, limit: usize) -> Option<u32> {
    let start = *offset;
    let value = varint(data, offset, limit)?;
    u32::try_from(value).ok().or_else(|| {
        *offset = start;
        None
    })
}

/// A zigzag varint (`decode_varint_i32`).
pub(super) fn varint_i32(data: &[u8], offset: &mut usize, limit: usize) -> Option<i32> {
    let zigzag = varint_u32(data, offset, limit)?;
    Some((zigzag >> 1).cast_signed() ^ (zigzag & 1).cast_signed().wrapping_neg())
}

/// The message of a bad varint in sample data.
pub(super) const BAD_VARINT: &str = "Invalid or incomplete varint in binary data";

/// Why a writer or reader operation failed, raised once no state is borrowed.
pub(super) enum Failure {
    /// An `OSError` from the system (`PyErr_SetFromErrno`), or a short write.
    Io(io::Error),
    /// A `ValueError`.
    Value(String),
    /// An `OverflowError`.
    Overflow(String),
    /// A `MemoryError`.
    Memory(&'static str),
    /// A `RuntimeError`.
    Runtime(String),
}

impl Failure {
    /// Raises the failure.
    pub(super) fn raise(self, rt: &mut Rt) -> Raised {
        match self {
            Self::Io(error) => match error.raw_os_error() {
                Some(errno) => crate::stdlib::posix::fd::raise_errno(rt, errno, Value::NONE),
                None => rt.raise(Exc::OSError, error.to_string()),
            },
            Self::Value(message) => rt.raise(Exc::ValueError, message),
            Self::Overflow(message) => rt.raise(Exc::OverflowError, message),
            Self::Memory(message) => rt.raise(Exc::MemoryError, message),
            Self::Runtime(message) => rt.raise(Exc::RuntimeError, message),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
