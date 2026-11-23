//! Shared output buffers and length conversion for streaming compression.

use abi::Value;
use objects::{PyResult, Rt};

use super::clinic;

/// Block sizes of CPython's `_BlocksOutputBuffer` (`pycore_blocks_output_buffer.h`).
const BLOCK_SIZES: [usize; 17] = [
    32 << 10,
    64 << 10,
    256 << 10,
    1 << 20,
    4 << 20,
    8 << 20,
    16 << 20,
    16 << 20,
    32 << 20,
    32 << 20,
    32 << 20,
    32 << 20,
    64 << 20,
    64 << 20,
    128 << 20,
    128 << 20,
    256 << 20,
];

/// The output of one compression call: a window that grows block by block, never beyond
/// `max_length` (CPython's `_BlocksOutputBuffer`).
pub(super) struct Output {
    data: Vec<u8>,
    end: usize,
    max: Option<usize>,
    blocks: usize,
}

impl Output {
    /// An output limited to `max` bytes when given, with its first block allocated.
    pub(super) fn new(max: Option<usize>) -> Self {
        let mut output = Self {
            data: Vec::new(),
            end: 0,
            max,
            blocks: 0,
        };
        output.grow();
        output
    }

    /// An unlimited output whose first block holds `size` bytes, the next blocks following
    /// the usual sequence (`_BlocksOutputBuffer_InitWithSize`); `None` when the first block
    /// cannot be allocated.
    pub(super) fn with_size(size: usize) -> Option<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(size).ok()?;
        Some(Self {
            data,
            end: size,
            max: None,
            blocks: 1,
        })
    }

    /// Adds the next block to the window (capped at the limit).
    pub(super) fn grow(&mut self) {
        let block = BLOCK_SIZES[self.blocks.min(BLOCK_SIZES.len() - 1)];
        self.blocks += 1;
        let block = self
            .max
            .map_or(block, |max| block.min(max.saturating_sub(self.end)));
        self.end += block;
        self.data.reserve_exact(self.end - self.data.len());
    }

    /// The free part of the window: where the library writes next, and how much.
    pub(super) fn window(&mut self) -> (*mut u8, usize) {
        let filled = self.data.len();
        (
            self.data.spare_capacity_mut().as_mut_ptr().cast(),
            self.end - filled,
        )
    }

    /// Records the bytes the library wrote: `left` bytes of the window are still free.
    ///
    /// # Safety
    /// The library initialized every byte of the window except the last `left`.
    pub(super) unsafe fn commit(&mut self, left: usize) {
        // SAFETY: the caller guarantees the bytes up to `end - left` are initialized, and
        // `end` never exceeds the reserved capacity.
        unsafe { self.data.set_len(self.end - left) };
    }

    /// Whether the window is full.
    pub(super) const fn full(&self) -> bool {
        self.data.len() == self.end
    }

    /// Whether the output reached `max_length` (`OutputBuffer_GetDataSize == max_length`).
    pub(super) fn at_limit(&self) -> bool {
        self.max == Some(self.data.len())
    }

    /// The bytes produced.
    pub(super) fn finish(self) -> Vec<u8> {
        self.data
    }
}

/// A `max_length` argument: negative means unlimited.
pub(super) fn max_length(rt: &mut Rt, value: Value) -> PyResult<Option<usize>> {
    let max = clinic::ssize(rt, value, -1)?;
    Ok(usize::try_from(max).ok())
}
