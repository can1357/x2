//! Streaming zstd for the binary profile format, over the system libzstd that `_zstd` uses
//! (ADR 0086); without one (`cfg(not(x2_zstd))`) zstd is unavailable, as in a CPython
//! built without `HAVE_ZSTD`.

#[cfg(x2_zstd)]
pub(super) use available::{Compressor, available, decompress};
#[cfg(not(x2_zstd))]
pub(super) use unavailable::{Compressor, available, decompress};

#[cfg(x2_zstd)]
mod available {
    use core::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};

    use super::super::format::Failure;

    /// `ZSTD_CCtx`.
    #[repr(C)]
    struct CCtx {
        _opaque: [u8; 0],
    }

    /// `ZSTD_DCtx`.
    #[repr(C)]
    struct DCtx {
        _opaque: [u8; 0],
    }

    /// `ZSTD_inBuffer`.
    #[repr(C)]
    struct InBuffer {
        src: *const c_void,
        size: usize,
        pos: usize,
    }

    /// `ZSTD_outBuffer`.
    #[repr(C)]
    struct OutBuffer {
        dst: *mut c_void,
        size: usize,
        pos: usize,
    }

    /// `ZSTD_c_compressionLevel`.
    const C_COMPRESSION_LEVEL: c_int = 100;
    /// `ZSTD_e_continue`.
    const E_CONTINUE: c_int = 0;
    /// `ZSTD_e_end`.
    const E_END: c_int = 2;
    /// `ZSTD_CONTENTSIZE_UNKNOWN`.
    const CONTENTSIZE_UNKNOWN: c_ulonglong = u64::MAX;
    /// `ZSTD_CONTENTSIZE_ERROR`.
    const CONTENTSIZE_ERROR: c_ulonglong = u64::MAX - 1;
    /// `COMPRESSED_BUFFER_SIZE`.
    const OUTPUT_SIZE: usize = 512 * 1024;
    /// `MIN_DECOMPRESS_BUFFER_SIZE`.
    const MIN_DECOMPRESS_SIZE: usize = 64 * 1024;
    /// `MAX_DECOMPRESS_SIZE`.
    const MAX_DECOMPRESS_SIZE: usize = 1 << 30;

    crate::stdlib::system_library::system_functions! {
        library = "libzstd", dlopen = x2_dlopen_zstd, variable = "X2_LIBZSTD_LIBRARY";
        fn ZSTD_isError(code: usize) -> c_uint;
        fn ZSTD_getErrorName(code: usize) -> *const c_char;
        fn ZSTD_DStreamOutSize() -> usize;
        fn ZSTD_createCCtx() -> *mut CCtx;
        fn ZSTD_freeCCtx(cctx: *mut CCtx) -> usize;
        fn ZSTD_CCtx_setParameter(cctx: *mut CCtx, parameter: c_int, value: c_int) -> usize;
        fn ZSTD_compressStream2(
            cctx: *mut CCtx,
            output: *mut OutBuffer,
            input: *mut InBuffer,
            end: c_int,
        ) -> usize;
        fn ZSTD_createDCtx() -> *mut DCtx;
        fn ZSTD_freeDCtx(dctx: *mut DCtx) -> usize;
        fn ZSTD_decompressStream(
            dctx: *mut DCtx,
            output: *mut OutBuffer,
            input: *mut InBuffer,
        ) -> usize;
        fn ZSTD_getFrameContentSize(src: *const c_void, size: usize) -> c_ulonglong;
    }

    /// Whether libzstd can be used (`binary_io_zstd_available`).
    #[cfg(x2_dlopen_zstd)]
    pub(in super::super) fn available() -> bool {
        load_system_library().is_ok()
    }

    /// Whether libzstd can be used (`binary_io_zstd_available`): it is linked.
    #[cfg(not(x2_dlopen_zstd))]
    pub(in super::super) const fn available() -> bool {
        true
    }

    fn is_error(code: usize) -> bool {
        // SAFETY: a pure function of the code.
        unsafe { ZSTD_isError(code) != 0 }
    }

    fn error_name(code: usize) -> String {
        // SAFETY: `ZSTD_getErrorName` returns a static NUL-terminated string for any code.
        unsafe { CStr::from_ptr(ZSTD_getErrorName(code)) }
            .to_string_lossy()
            .into_owned()
    }

    /// A compression stream at level 5 (`ZstdCompressor`).
    pub(in super::super) struct Compressor {
        context: *mut CCtx,
        output: Vec<u8>,
    }

    impl Compressor {
        /// `writer_init_zstd`; the caller has checked [`available`].
        pub(in super::super) fn new() -> Result<Self, Failure> {
            // SAFETY: creating a context has no preconditions.
            let context = unsafe { ZSTD_createCCtx() };
            if context.is_null() {
                return Err(Failure::Memory("Failed to create zstd compression context"));
            }
            // SAFETY: `context` is a live compression context.
            let result = unsafe { ZSTD_CCtx_setParameter(context, C_COMPRESSION_LEVEL, 5) };
            if is_error(result) {
                // SAFETY: `context` is live and not used again.
                unsafe { ZSTD_freeCCtx(context) };
                return Err(Failure::Runtime(format!(
                    "Failed to set zstd compression level: {}",
                    error_name(result)
                )));
            }
            Ok(Self {
                context,
                output: vec![0; OUTPUT_SIZE],
            })
        }

        /// Compresses `input` (`ZSTD_e_continue`), passing output to `sink`.
        pub(in super::super) fn compress(
            &mut self,
            input: &[u8],
            sink: &mut dyn FnMut(&[u8]) -> Result<(), Failure>,
        ) -> Result<(), Failure> {
            let mut source = InBuffer {
                src: input.as_ptr().cast(),
                size: input.len(),
                pos: 0,
            };
            while source.pos < source.size {
                let written = self
                    .step(&mut source, E_CONTINUE, "zstd compression error: ")?
                    .0;
                if written > 0 {
                    sink(&self.output[..written])?;
                }
            }
            Ok(())
        }

        /// Ends the frame (`ZSTD_e_end`), passing output to `sink`.
        pub(in super::super) fn finish(
            &mut self,
            sink: &mut dyn FnMut(&[u8]) -> Result<(), Failure>,
        ) -> Result<(), Failure> {
            let mut source = InBuffer {
                src: core::ptr::null(),
                size: 0,
                pos: 0,
            };
            loop {
                let (written, remaining) =
                    self.step(&mut source, E_END, "zstd finalization error: ")?;
                if written > 0 {
                    sink(&self.output[..written])?;
                }
                if remaining == 0 {
                    return Ok(());
                }
            }
        }

        /// One `ZSTD_compressStream2` call into the output buffer: bytes written, result.
        fn step(
            &mut self,
            source: &mut InBuffer,
            end: c_int,
            prefix: &str,
        ) -> Result<(usize, usize), Failure> {
            let mut target = OutBuffer {
                dst: self.output.as_mut_ptr().cast(),
                size: self.output.len(),
                pos: 0,
            };
            // SAFETY: the context is live; both buffers describe valid memory.
            let result =
                unsafe { ZSTD_compressStream2(self.context, &raw mut target, source, end) };
            if is_error(result) {
                return Err(Failure::Io(std::io::Error::other(format!(
                    "{prefix}{}",
                    error_name(result)
                ))));
            }
            Ok((target.pos, result))
        }
    }

    impl Drop for Compressor {
        fn drop(&mut self) {
            // SAFETY: the context is live and dropped once.
            unsafe { ZSTD_freeCCtx(self.context) };
        }
    }

    /// Frees a decompression context when dropped.
    struct Decompression(*mut DCtx);

    impl Drop for Decompression {
        fn drop(&mut self) {
            // SAFETY: the context is live and dropped once.
            unsafe { ZSTD_freeDCtx(self.0) };
        }
    }

    /// Decompresses the sample region (`reader_decompress_samples`).
    pub(in super::super) fn decompress(compressed: &[u8]) -> Result<Vec<u8>, Failure> {
        // SAFETY: creating a context has no preconditions.
        let context = unsafe { ZSTD_createDCtx() };
        if context.is_null() {
            return Err(Failure::Memory(
                "Failed to create zstd decompression context",
            ));
        }
        let context = Decompression(context);
        // SAFETY: `compressed` is readable for its length.
        let content =
            unsafe { ZSTD_getFrameContentSize(compressed.as_ptr().cast(), compressed.len()) };
        if content == CONTENTSIZE_ERROR {
            return Err(Failure::Value("Corrupted zstd frame header".to_owned()));
        }
        let mut size = match usize::try_from(content) {
            Ok(exact) if content != CONTENTSIZE_UNKNOWN && exact <= MAX_DECOMPRESS_SIZE => exact,
            // SAFETY: a pure query.
            _ => (unsafe { ZSTD_DStreamOutSize() } * 4).max(MIN_DECOMPRESS_SIZE),
        };
        let mut output = vec![0u8; size];
        let mut source = InBuffer {
            src: compressed.as_ptr().cast(),
            size: compressed.len(),
            pos: 0,
        };
        let mut total = 0;
        let mut last = 0;
        while source.pos < source.size {
            if total >= size {
                if size > usize::MAX / 2 || size * 2 > MAX_DECOMPRESS_SIZE {
                    return Err(Failure::Memory("Decompressed data exceeds maximum size"));
                }
                size *= 2;
                output.resize(size, 0);
            }
            let mut target = OutBuffer {
                // SAFETY: `total < size`, inside `output`.
                dst: unsafe { output.as_mut_ptr().add(total) }.cast(),
                size: size - total,
                pos: 0,
            };
            // SAFETY: the context is live; both buffers describe valid memory.
            last = unsafe { ZSTD_decompressStream(context.0, &raw mut target, &raw mut source) };
            if is_error(last) {
                return Err(Failure::Value(format!(
                    "zstd decompression error: {}",
                    error_name(last)
                )));
            }
            total += target.pos;
        }
        if last != 0 {
            return Err(Failure::Value(
                "Incomplete zstd frame: data may be truncated".to_owned(),
            ));
        }
        output.truncate(total);
        Ok(output)
    }
}

#[cfg(not(x2_zstd))]
mod unavailable {
    use super::super::format::Failure;

    /// Whether libzstd can be used: this build has none.
    pub(in super::super) const fn available() -> bool {
        false
    }

    /// A compression stream; none can exist without libzstd.
    pub(in super::super) enum Compressor {}

    impl Compressor {
        /// `writer_init_zstd` without `HAVE_ZSTD`.
        pub(in super::super) fn new() -> Result<Self, Failure> {
            Err(Failure::Runtime(
                "zstd compression requested but not available (HAVE_ZSTD not defined)".to_owned(),
            ))
        }

        /// Compresses `input`.
        pub(in super::super) fn compress(
            &mut self,
            _input: &[u8],
            _sink: &mut dyn FnMut(&[u8]) -> Result<(), Failure>,
        ) -> Result<(), Failure> {
            match *self {}
        }

        /// Ends the frame.
        pub(in super::super) fn finish(
            &mut self,
            _sink: &mut dyn FnMut(&[u8]) -> Result<(), Failure>,
        ) -> Result<(), Failure> {
            match *self {}
        }
    }

    /// Decompresses the sample region: impossible without libzstd.
    pub(in super::super) fn decompress(_compressed: &[u8]) -> Result<Vec<u8>, Failure> {
        Err(Failure::Runtime(
            "File uses zstd compression but zstd support not compiled in".to_owned(),
        ))
    }
}
