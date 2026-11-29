//! One-shot raw DEFLATE and gzip over libdeflate's stable C API.

use core::ffi::{c_int, c_void};
use core::ptr::NonNull;

use super::CodecResult;

crate::stdlib::system_library::system_functions! {
    library = "libdeflate", dlopen = x2_dlopen_libdeflate, variable = "X2_LIBDEFLATE_LIBRARY";
    fn libdeflate_alloc_compressor(level: c_int) -> *mut c_void;
    fn libdeflate_free_compressor(ctx: *mut c_void);
    fn libdeflate_gzip_compress_bound(ctx: *mut c_void, len: usize) -> usize;
    fn libdeflate_deflate_compress_bound(ctx: *mut c_void, len: usize) -> usize;
    fn libdeflate_gzip_compress(
        ctx: *mut c_void, input: *const u8, len: usize, output: *mut u8, capacity: usize,
    ) -> usize;
    fn libdeflate_deflate_compress(
        ctx: *mut c_void, input: *const u8, len: usize, output: *mut u8, capacity: usize,
    ) -> usize;
    fn libdeflate_alloc_decompressor() -> *mut c_void;
    fn libdeflate_free_decompressor(ctx: *mut c_void);
    fn libdeflate_gzip_decompress(
        ctx: *mut c_void, input: *const u8, len: usize, output: *mut u8, capacity: usize, written: *mut usize,
    ) -> c_int;
    fn libdeflate_deflate_decompress(
        ctx: *mut c_void, input: *const u8, len: usize, output: *mut u8, capacity: usize, written: *mut usize,
    ) -> c_int;
}

struct Context(NonNull<c_void>, unsafe extern "C" fn(*mut c_void));

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context holds one allocation, paired with its own destructor.
        unsafe { (self.1)(self.0.as_ptr()) };
    }
}

pub(super) fn compress(input: &[u8], gzip: bool, level: c_int) -> CodecResult {
    #[cfg(x2_dlopen_libdeflate)]
    load_system_library().map_err(|message| Some(message.to_owned()))?;
    // SAFETY: level is already validated (0..=12).
    let ctx = Context(NonNull::new(unsafe { libdeflate_alloc_compressor(level) }).ok_or(None)?, libdeflate_free_compressor);
    type Bound = unsafe extern "C" fn(*mut c_void, usize) -> usize;
    type Encode = unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut u8, usize) -> usize;
    let (bound, encode): (Bound, Encode) = if gzip {
        (libdeflate_gzip_compress_bound, libdeflate_gzip_compress)
    } else {
        (libdeflate_deflate_compress_bound, libdeflate_deflate_compress)
    };
    let mut out = Vec::new();
    // SAFETY: the live compressor's output bound for the supplied length.
    let capacity = unsafe { bound(ctx.0.as_ptr(), input.len()) };
    out.try_reserve_exact(capacity).map_err(|_| None)?;
    // SAFETY: the input is live and capacity bytes of output are reserved but uninitialized.
    let n = unsafe { encode(ctx.0.as_ptr(), input.as_ptr(), input.len(), out.as_mut_ptr(), capacity) };
    if n == 0 {
        return Err(Some("libdeflate error: insufficient space".to_owned()));
    }
    // SAFETY: libdeflate initialized the first `n` bytes.
    unsafe { out.set_len(n) };
    Ok(out)
}

pub(super) fn decompress(input: &[u8], gzip: bool) -> CodecResult {
    #[cfg(x2_dlopen_libdeflate)]
    load_system_library().map_err(|message| Some(message.to_owned()))?;
    // SAFETY: allocates a fresh independent decoder with libdeflate's default allocator.
    let ctx = Context(NonNull::new(unsafe { libdeflate_alloc_decompressor() }).ok_or(None)?, libdeflate_free_decompressor);
    let decode = if gzip { libdeflate_gzip_decompress } else { libdeflate_deflate_decompress };
    const MAX_OUTPUT: usize = u32::MAX as usize;
    let mut capacity = input.len().clamp(32, MAX_OUTPUT);
    if gzip && input.len() > 64 {
        // The gzip trailer's ISIZE is untrusted; large values use ordinary growth.
        let estimated = u32::from_le_bytes(input[input.len() - 4..].try_into().unwrap()) as usize;
        if estimated > 0 && estimated < 256 * 1024 * 1024 {
            capacity = estimated.max(64);
        }
    }
    let mut out = Vec::new();
    loop {
        out.try_reserve_exact(capacity).map_err(|_| None)?;
        let mut written = 0;
        // SAFETY: the input is live and capacity bytes of output are reserved. `written`
        // records exactly how many bytes were initialized when the call succeeds.
        let status = unsafe { decode(ctx.0.as_ptr(), input.as_ptr(), input.len(), out.as_mut_ptr(), capacity, &raw mut written) };
        match status {
            0 => {
                // SAFETY: this many bytes of the allocation were initialized.
                unsafe { out.set_len(written) };
                return Ok(out);
            }
            3 if capacity < MAX_OUTPUT => capacity = capacity.saturating_mul(2).min(MAX_OUTPUT),
            3 => return Err(Some(format!("Cannot create a Buffer larger than {MAX_OUTPUT} bytes"))),
            2 => return Err(Some("libdeflate returned an error: short output".to_owned())),
            _ => return Err(Some("libdeflate returned an error: bad data".to_owned())),
        }
    }
}
