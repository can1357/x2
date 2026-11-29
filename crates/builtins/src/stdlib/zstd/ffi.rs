//! Declarations of the libzstd API `_zstd` calls, following `zstd.h` and `zdict.h` of zstd
//! 1.5 (stable API only). The build script links libzstd (ADR 0086).

use core::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};

/// `ZSTD_CCtx`.
#[repr(C)]
pub(super) struct CCtx {
    _opaque: [u8; 0],
}

/// `ZSTD_DCtx`.
#[repr(C)]
pub(super) struct DCtx {
    _opaque: [u8; 0],
}

/// `ZSTD_CDict`.
#[repr(C)]
pub(super) struct CDict {
    _opaque: [u8; 0],
}

/// `ZSTD_DDict`.
#[repr(C)]
pub(super) struct DDict {
    _opaque: [u8; 0],
}

/// `ZSTD_inBuffer`.
#[repr(C)]
pub(super) struct InBuffer {
    /// Start of the input.
    pub(super) src: *const c_void,
    /// Size of the input.
    pub(super) size: usize,
    /// Bytes consumed so far.
    pub(super) pos: usize,
}

/// `ZSTD_outBuffer`.
#[repr(C)]
pub(super) struct OutBuffer {
    /// Start of the output window.
    pub(super) dst: *mut c_void,
    /// Size of the output window.
    pub(super) size: usize,
    /// Bytes written so far.
    pub(super) pos: usize,
}

/// `ZSTD_bounds`.
#[repr(C)]
pub(super) struct Bounds {
    /// An error code when the parameter is unknown.
    pub(super) error: usize,
    /// The smallest accepted value.
    pub(super) lower_bound: c_int,
    /// The largest accepted value.
    pub(super) upper_bound: c_int,
}

/// `ZDICT_params_t`.
#[repr(C)]
pub(super) struct DictParams {
    /// The level to optimize for; 0 means the default.
    pub(super) compression_level: c_int,
    /// Logging to stderr; 0 is none.
    pub(super) notification_level: c_uint,
    /// A forced dictionary id; 0 picks a random one.
    pub(super) dict_id: c_uint,
}

/// `ZSTD_c_compressionLevel`.
pub(super) const C_COMPRESSION_LEVEL: c_int = 100;
/// `ZSTD_c_windowLog`.
pub(super) const C_WINDOW_LOG: c_int = 101;
/// `ZSTD_c_hashLog`.
pub(super) const C_HASH_LOG: c_int = 102;
/// `ZSTD_c_chainLog`.
pub(super) const C_CHAIN_LOG: c_int = 103;
/// `ZSTD_c_searchLog`.
pub(super) const C_SEARCH_LOG: c_int = 104;
/// `ZSTD_c_minMatch`.
pub(super) const C_MIN_MATCH: c_int = 105;
/// `ZSTD_c_targetLength`.
pub(super) const C_TARGET_LENGTH: c_int = 106;
/// `ZSTD_c_strategy`.
pub(super) const C_STRATEGY: c_int = 107;
/// `ZSTD_c_enableLongDistanceMatching`.
pub(super) const C_ENABLE_LONG_DISTANCE_MATCHING: c_int = 160;
/// `ZSTD_c_ldmHashLog`.
pub(super) const C_LDM_HASH_LOG: c_int = 161;
/// `ZSTD_c_ldmMinMatch`.
pub(super) const C_LDM_MIN_MATCH: c_int = 162;
/// `ZSTD_c_ldmBucketSizeLog`.
pub(super) const C_LDM_BUCKET_SIZE_LOG: c_int = 163;
/// `ZSTD_c_ldmHashRateLog`.
pub(super) const C_LDM_HASH_RATE_LOG: c_int = 164;
/// `ZSTD_c_contentSizeFlag`.
pub(super) const C_CONTENT_SIZE_FLAG: c_int = 200;
/// `ZSTD_c_checksumFlag`.
pub(super) const C_CHECKSUM_FLAG: c_int = 201;
/// `ZSTD_c_dictIDFlag`.
pub(super) const C_DICT_ID_FLAG: c_int = 202;
/// `ZSTD_c_nbWorkers`.
pub(super) const C_NB_WORKERS: c_int = 400;
/// `ZSTD_c_jobSize`.
pub(super) const C_JOB_SIZE: c_int = 401;
/// `ZSTD_c_overlapLog`.
pub(super) const C_OVERLAP_LOG: c_int = 402;
/// `ZSTD_d_windowLogMax`.
pub(super) const D_WINDOW_LOG_MAX: c_int = 100;

/// `ZSTD_e_continue`.
pub(super) const E_CONTINUE: c_int = 0;
/// `ZSTD_e_flush`.
pub(super) const E_FLUSH: c_int = 1;
/// `ZSTD_e_end`.
pub(super) const E_END: c_int = 2;

/// `ZSTD_reset_session_only`.
pub(super) const RESET_SESSION_ONLY: c_int = 1;

/// `ZSTD_CLEVEL_DEFAULT`.
pub(super) const CLEVEL_DEFAULT: c_int = 3;

/// `ZSTD_CONTENTSIZE_UNKNOWN`.
pub(super) const CONTENTSIZE_UNKNOWN: c_ulonglong = u64::MAX;
/// `ZSTD_CONTENTSIZE_ERROR`.
pub(super) const CONTENTSIZE_ERROR: c_ulonglong = u64::MAX - 1;

// `build.rs` links libzstd (statically on macOS) unless it is opened on first use.
crate::stdlib::system_library::system_functions! {
    library = "libzstd", dlopen = x2_dlopen_zstd, variable = "X2_LIBZSTD_LIBRARY";
    pub(super) fn ZSTD_versionNumber() -> c_uint;
    pub(super) fn ZSTD_versionString() -> *const c_char;
    pub(super) fn ZSTD_isError(code: usize) -> c_uint;
    pub(super) fn ZSTD_getErrorName(code: usize) -> *const c_char;
    pub(super) fn ZSTD_minCLevel() -> c_int;
    pub(super) fn ZSTD_maxCLevel() -> c_int;
    pub(super) fn ZSTD_defaultCLevel() -> c_int;
    pub(super) fn ZSTD_DStreamOutSize() -> usize;
    pub(super) fn ZSTD_compressBound(src_size: usize) -> usize;
    pub(super) fn ZSTD_compress(
        dst: *mut c_void, capacity: usize, src: *const c_void, len: usize, level: c_int,
    ) -> usize;
    pub(super) fn ZSTD_decompress(
        dst: *mut c_void, capacity: usize, src: *const c_void, len: usize,
    ) -> usize;
    pub(super) fn ZSTD_findDecompressedSize(src: *const c_void, len: usize) -> c_ulonglong;
    pub(super) fn ZSTD_getErrorCode(code: usize) -> c_int;
    pub(super) fn ZSTD_cParam_getBounds(parameter: c_int) -> Bounds;
    pub(super) fn ZSTD_dParam_getBounds(parameter: c_int) -> Bounds;

    pub(super) fn ZSTD_createCCtx() -> *mut CCtx;
    pub(super) fn ZSTD_freeCCtx(cctx: *mut CCtx) -> usize;
    pub(super) fn ZSTD_sizeof_CCtx(cctx: *const CCtx) -> usize;
    pub(super) fn ZSTD_CCtx_setParameter(cctx: *mut CCtx, parameter: c_int, value: c_int) -> usize;
    pub(super) fn ZSTD_CCtx_setPledgedSrcSize(cctx: *mut CCtx, size: c_ulonglong) -> usize;
    pub(super) fn ZSTD_CCtx_reset(cctx: *mut CCtx, reset: c_int) -> usize;
    pub(super) fn ZSTD_CCtx_loadDictionary(cctx: *mut CCtx, dict: *const c_void, size: usize) -> usize;
    pub(super) fn ZSTD_CCtx_refCDict(cctx: *mut CCtx, cdict: *const CDict) -> usize;
    pub(super) fn ZSTD_CCtx_refPrefix(cctx: *mut CCtx, prefix: *const c_void, size: usize) -> usize;
    pub(super) fn ZSTD_compressStream2(
        cctx: *mut CCtx,
        output: *mut OutBuffer,
        input: *mut InBuffer,
        end: c_int,
    ) -> usize;
    pub(super) fn ZSTD_createCDict(dict: *const c_void, size: usize, level: c_int) -> *mut CDict;
    pub(super) fn ZSTD_freeCDict(cdict: *mut CDict) -> usize;

    pub(super) fn ZSTD_createDCtx() -> *mut DCtx;
    pub(super) fn ZSTD_freeDCtx(dctx: *mut DCtx) -> usize;
    pub(super) fn ZSTD_sizeof_DCtx(dctx: *const DCtx) -> usize;
    pub(super) fn ZSTD_DCtx_setParameter(dctx: *mut DCtx, parameter: c_int, value: c_int) -> usize;
    pub(super) fn ZSTD_DCtx_reset(dctx: *mut DCtx, reset: c_int) -> usize;
    pub(super) fn ZSTD_DCtx_loadDictionary(dctx: *mut DCtx, dict: *const c_void, size: usize) -> usize;
    pub(super) fn ZSTD_DCtx_refDDict(dctx: *mut DCtx, ddict: *const DDict) -> usize;
    pub(super) fn ZSTD_DCtx_refPrefix(dctx: *mut DCtx, prefix: *const c_void, size: usize) -> usize;
    pub(super) fn ZSTD_decompressStream(
        dctx: *mut DCtx,
        output: *mut OutBuffer,
        input: *mut InBuffer,
    ) -> usize;
    pub(super) fn ZSTD_createDDict(dict: *const c_void, size: usize) -> *mut DDict;
    pub(super) fn ZSTD_freeDDict(ddict: *mut DDict) -> usize;

    pub(super) fn ZSTD_getDictID_fromDict(dict: *const c_void, size: usize) -> c_uint;
    pub(super) fn ZSTD_getDictID_fromFrame(src: *const c_void, size: usize) -> c_uint;
    pub(super) fn ZSTD_getFrameContentSize(src: *const c_void, size: usize) -> c_ulonglong;
    pub(super) fn ZSTD_findFrameCompressedSize(src: *const c_void, size: usize) -> usize;

    pub(super) fn ZDICT_isError(code: usize) -> c_uint;
    pub(super) fn ZDICT_trainFromBuffer(
        dict: *mut c_void,
        capacity: usize,
        samples: *const c_void,
        sample_sizes: *const usize,
        count: c_uint,
    ) -> usize;
    pub(super) fn ZDICT_finalizeDictionary(
        dict: *mut c_void,
        capacity: usize,
        content: *const c_void,
        content_size: usize,
        samples: *const c_void,
        sample_sizes: *const usize,
        count: c_uint,
        parameters: DictParams,
    ) -> usize;
}

/// Whether a libzstd result is an error code.
pub(super) fn is_error(code: usize) -> bool {
    // SAFETY: a pure function of the code.
    unsafe { ZSTD_isError(code) != 0 }
}

/// libzstd's name of an error code (`ZSTD_getErrorName`).
pub(super) fn error_name(code: usize) -> String {
    // SAFETY: `ZSTD_getErrorName` returns a static NUL-terminated string for any code.
    unsafe { CStr::from_ptr(ZSTD_getErrorName(code)) }
        .to_string_lossy()
        .into_owned()
}
