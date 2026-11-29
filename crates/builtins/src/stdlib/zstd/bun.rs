//! Bun's one-shot Zstandard codec, independent of the VM so it can run on the work pool.

use core::ffi::c_int;

use super::ffi;

/// Compression/decompression message, or `None` for out of memory.
pub(in crate::stdlib) type Result = core::result::Result<Vec<u8>, Option<String>>;

pub(in crate::stdlib) fn run(input: &[u8], level: c_int) -> Result {
    #[cfg(x2_dlopen_zstd)]
    ffi::load_system_library().map_err(|message| Some(message.to_owned()))?;
    if level == 0 {
        decompress(input)
    } else {
        compress(input, level)
    }
}

fn reserve(size: usize) -> Result {
    let mut output = Vec::new();
    output.try_reserve_exact(size).map_err(|_| None)?;
    Ok(output)
}

fn compress(input: &[u8], level: c_int) -> Result {
    // SAFETY: this only inspects the length.
    let capacity = unsafe { ffi::ZSTD_compressBound(input.len()) };
    if ffi::is_error(capacity) {
        return Err(Some("Input is too large to compress".to_owned()));
    }
    let mut output = reserve(capacity)?;
    // SAFETY: `output` has uninitialized spare capacity; `input` is a live slice.
    let n = unsafe {
        ffi::ZSTD_compress(output.as_mut_ptr().cast(), capacity, input.as_ptr().cast(), input.len(), level)
    };
    if ffi::is_error(n) {
        return Err(Some(ffi::error_name(n)));
    }
    // SAFETY: libzstd initialized the first `n` bytes.
    unsafe { output.set_len(n) };
    Ok(output)
}

fn decompress_error(status: usize, fallback: &str) -> Option<String> {
    const MEMORY_ALLOCATION: c_int = 64;
    // SAFETY: a pure function of the status code.
    (unsafe { ffi::ZSTD_getErrorCode(status) } != MEMORY_ALLOCATION)
        .then(|| format!("Decompression failed: {fallback}"))
}

fn decompress(input: &[u8]) -> Result {
    const MAX_PREALLOCATE: usize = 16 * 1024 * 1024;
    // Validate frame boundaries even for inputs whose output size is not stored in the header.
    // SAFETY: `input` is live for the call.
    let size = unsafe { ffi::ZSTD_findDecompressedSize(input.as_ptr().cast(), input.len()) };
    match size {
        ffi::CONTENTSIZE_ERROR => Err(Some("Decompression failed: InvalidZstdData".to_owned())),
        size if size > MAX_PREALLOCATE as u64 => {
            let capacity = if size == ffi::CONTENTSIZE_UNKNOWN {
                input.len().clamp(4096, MAX_PREALLOCATE)
            } else {
                MAX_PREALLOCATE
            };
            decompress_stream(input, reserve(capacity)?)
        }
        size => {
            let capacity = size as usize;
            let mut output = reserve(capacity)?;
            // SAFETY: `output` has `capacity` spare bytes and `input` is still live.
            let n = unsafe {
                ffi::ZSTD_decompress(output.as_mut_ptr().cast(), capacity, input.as_ptr().cast(), input.len())
            };
            if ffi::is_error(n) {
                return Err(decompress_error(n, "DecompressionFailed"));
            }
            // SAFETY: libzstd initialized the first `n` bytes.
            unsafe { output.set_len(n) };
            Ok(output)
        }
    }
}

struct Decoder(core::ptr::NonNull<ffi::DCtx>);

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: each decoder owns one live libzstd context.
        unsafe { ffi::ZSTD_freeDCtx(self.0.as_ptr()) };
    }
}

fn decompress_stream(input: &[u8], mut output: Vec<u8>) -> Result {
    // SAFETY: an independent libzstd context, initialized to decode a frame.
    let decoder = Decoder(core::ptr::NonNull::new(unsafe { ffi::ZSTD_createDCtx() })
        .ok_or_else(|| Some("Decompression failed: ZstdFailedToCreateInstance".to_owned()))?);
    let mut input = ffi::InBuffer { src: input.as_ptr().cast(), size: input.len(), pos: 0 };
    loop {
        output.try_reserve(4096).map_err(|_| None)?;
        let spare = output.spare_capacity_mut();
        let mut window = ffi::OutBuffer { dst: spare.as_mut_ptr().cast(), size: spare.len(), pos: 0 };
        // SAFETY: the decoder and live input/out windows outlive this call.
        let status = unsafe { ffi::ZSTD_decompressStream(decoder.0.as_ptr(), &raw mut window, &raw mut input) };
        if ffi::is_error(status) {
            return Err(decompress_error(status, "ZstdDecompressionError"));
        }
        // SAFETY: libzstd initialized `window.pos` spare bytes.
        unsafe { output.set_len(output.len() + window.pos) };
        if input.pos == input.size {
            if status == 0 {
                return Ok(output);
            }
            if window.pos < window.size {
                return Err(Some("Decompression failed: ZstdDecompressionError".to_owned()));
            }
        }
    }
}
