//! The system libffi: the declarations `_ctypes` calls through (`ffi.h`, `ffitarget.h`).
//!
//! Layouts follow the macOS SDK headers (`usr/include/ffi`) for arm64 and x86-64, which agree
//! with upstream libffi 3.4 on Linux for those architectures, except that Apple's arm64
//! `ffi_cif` carries the extra `aarch64_nfixedargs` field.

use core::ffi::{c_int, c_uint, c_void};
use core::ptr;

/// `ffi_type`: size, alignment, type id and (for structs) the NULL-terminated element list.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FfiType {
    /// `sizeof` the type (0 until `ffi_prep_cif` computes a struct's size).
    pub size: usize,
    /// Alignment in bytes.
    pub alignment: u16,
    /// One of the `TYPE_*` ids.
    pub kind: u16,
    /// Struct members (NULL-terminated), or null.
    pub elements: *mut *mut Self,
}

impl FfiType {
    /// A type with no members and all fields zero.
    pub const EMPTY: Self = Self {
        size: 0,
        alignment: 0,
        kind: TYPE_VOID,
        elements: ptr::null_mut(),
    };
}

/// `ffi_cif`: a prepared call interface.
#[repr(C)]
#[derive(Debug)]
pub struct FfiCif {
    abi: c_uint,
    nargs: c_uint,
    arg_types: *mut *mut FfiType,
    rtype: *mut FfiType,
    bytes: c_uint,
    flags: c_uint,
    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    aarch64_nfixedargs: c_uint,
}

impl FfiCif {
    /// A zeroed interface for `ffi_prep_cif` to fill.
    pub const fn new() -> Self {
        Self {
            abi: 0,
            nargs: 0,
            arg_types: ptr::null_mut(),
            rtype: ptr::null_mut(),
            bytes: 0,
            flags: 0,
            #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
            aarch64_nfixedargs: 0,
        }
    }
}

/// The opaque `ffi_closure`, only ever handled through pointers from `ffi_closure_alloc`.
#[repr(C)]
pub struct FfiClosure {
    _private: [u8; 0],
}

/// Byte size of `ffi_closure` (trampoline table and entry, cif, function, user data).
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub const CLOSURE_SIZE: usize = 5 * size_of::<usize>();
/// Byte size of `ffi_closure` (`FFI_TRAMPOLINE_SIZE` 24, cif, function, user data).
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
pub const CLOSURE_SIZE: usize = 24 + 3 * size_of::<usize>();
/// Byte size of `ffi_closure` (`FFI_TRAMPOLINE_SIZE` 32 since libffi 3.4: ENDBR64, LEA, JMP,
/// padding, pointer; cif, function, user data). libffi writes the user data at offset 48, so a
/// smaller allocation lets `ffi_prep_closure_loc` overrun the block.
#[cfg(target_arch = "x86_64")]
pub const CLOSURE_SIZE: usize = 32 + 3 * size_of::<usize>();

/// `FFI_DEFAULT_ABI` (`FFI_SYSV` on arm64).
#[cfg(target_arch = "aarch64")]
pub const DEFAULT_ABI: c_uint = 1;
/// `FFI_DEFAULT_ABI` (`FFI_UNIX64` on x86-64).
#[cfg(target_arch = "x86_64")]
pub const DEFAULT_ABI: c_uint = 2;

/// `FFI_OK`.
pub const OK: c_int = 0;

/// `FFI_TYPE_VOID`.
pub const TYPE_VOID: u16 = 0;
/// `FFI_TYPE_UINT8`.
pub const TYPE_UINT8: u16 = 5;
/// `FFI_TYPE_SINT8`.
pub const TYPE_SINT8: u16 = 6;
/// `FFI_TYPE_UINT16`.
pub const TYPE_UINT16: u16 = 7;
/// `FFI_TYPE_SINT16`.
pub const TYPE_SINT16: u16 = 8;
/// `FFI_TYPE_UINT32`.
pub const TYPE_UINT32: u16 = 9;
/// `FFI_TYPE_SINT32`.
pub const TYPE_SINT32: u16 = 10;
/// `FFI_TYPE_UINT64`.
pub const TYPE_UINT64: u16 = 11;
/// `FFI_TYPE_SINT64`.
pub const TYPE_SINT64: u16 = 12;
/// `FFI_TYPE_STRUCT`.
pub const TYPE_STRUCT: u16 = 13;

/// The C callback libffi runs for a closure.
pub type ClosureFn = unsafe extern "C" fn(*mut FfiCif, *mut c_void, *mut *mut c_void, *mut c_void);

#[link(name = "ffi")]
unsafe extern "C" {
    /// `void`.
    pub safe static ffi_type_void: FfiType;
    /// `uint8_t`.
    pub safe static ffi_type_uint8: FfiType;
    /// `int8_t`.
    pub safe static ffi_type_sint8: FfiType;
    /// `uint16_t`.
    pub safe static ffi_type_uint16: FfiType;
    /// `int16_t`.
    pub safe static ffi_type_sint16: FfiType;
    /// `uint32_t`.
    pub safe static ffi_type_uint32: FfiType;
    /// `int32_t`.
    pub safe static ffi_type_sint32: FfiType;
    /// `uint64_t`.
    pub safe static ffi_type_uint64: FfiType;
    /// `int64_t`.
    pub safe static ffi_type_sint64: FfiType;
    /// `float`.
    pub safe static ffi_type_float: FfiType;
    /// `double`.
    pub safe static ffi_type_double: FfiType;
    /// `long double`.
    #[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
    pub safe static ffi_type_longdouble: FfiType;
    /// `void *`.
    pub safe static ffi_type_pointer: FfiType;
    /// `float complex`.
    pub safe static ffi_type_complex_float: FfiType;
    /// `double complex`.
    pub safe static ffi_type_complex_double: FfiType;
    /// `long double complex`.
    #[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
    pub safe static ffi_type_complex_longdouble: FfiType;

    /// Prepares `cif` for a call with `nargs` fixed arguments.
    pub fn ffi_prep_cif(
        cif: *mut FfiCif,
        abi: c_uint,
        nargs: c_uint,
        rtype: *mut FfiType,
        atypes: *mut *mut FfiType,
    ) -> c_int;

    /// Prepares `cif` for a variadic call (`nfixed` named arguments of `ntotal`).
    pub fn ffi_prep_cif_var(
        cif: *mut FfiCif,
        abi: c_uint,
        nfixed: c_uint,
        ntotal: c_uint,
        rtype: *mut FfiType,
        atypes: *mut *mut FfiType,
    ) -> c_int;

    /// Calls `function` through `cif`; the result lands in `rvalue`.
    pub fn ffi_call(
        cif: *mut FfiCif,
        function: *const c_void,
        rvalue: *mut c_void,
        avalues: *mut *mut c_void,
    );

    /// Allocates writable closure memory; `code` receives its executable address.
    pub fn ffi_closure_alloc(size: usize, code: *mut *mut c_void) -> *mut FfiClosure;

    /// Frees memory from `ffi_closure_alloc`.
    pub fn ffi_closure_free(closure: *mut FfiClosure);

    /// Fills `closure` to call `function(cif, result, args, user_data)` when `codeloc` runs.
    pub fn ffi_prep_closure_loc(
        closure: *mut FfiClosure,
        cif: *mut FfiCif,
        function: ClosureFn,
        user_data: *mut c_void,
        codeloc: *mut c_void,
    ) -> c_int;
}

// On arm64 Darwin `long double` is `double`, and libffi's header defines the long-double
// descriptors as macros for the double ones instead of exporting symbols.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub use self::{
    ffi_type_complex_double as ffi_type_complex_longdouble, ffi_type_double as ffi_type_longdouble,
};

/// A pointer to one of libffi's predefined types, as `ffi_type` fields want it.
pub const fn ptr_of(ty: &'static FfiType) -> *mut FfiType {
    ptr::from_ref(ty).cast_mut()
}

/// `sizeof(long double)` on this target.
#[cfg(target_arch = "aarch64")]
pub const LONG_DOUBLE_SIZE: usize = 8;
/// `sizeof(long double)` on this target.
#[cfg(target_arch = "x86_64")]
pub const LONG_DOUBLE_SIZE: usize = 16;

/// Stores `value` as a C `long double` at `out` (`LONG_DOUBLE_SIZE` bytes).
#[cfg(target_arch = "aarch64")]
pub fn store_long_double(out: &mut [u8], value: f64) {
    out[..8].copy_from_slice(&value.to_ne_bytes());
}

/// Reads the C `long double` at `data` as the nearest `f64`.
#[cfg(target_arch = "aarch64")]
pub fn load_long_double(data: &[u8]) -> f64 {
    f64::from_ne_bytes(data[..8].try_into().expect("8 bytes"))
}

/// Stores `value` as an x87 80-bit extended `long double` at `out` (16 bytes, padding zero).
#[cfg(target_arch = "x86_64")]
pub fn store_long_double(out: &mut [u8], value: f64) {
    let bits = value.to_bits();
    let sign = u16::from(bits >> 63 != 0) << 15;
    let exponent = ((bits >> 52) & 0x7ff) as u16;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (exponent, mantissa) = if exponent == 0x7ff {
        // Infinity (explicit integer bit set, zero fraction) or NaN (quiet bit kept).
        (0x7fff, (1_u64 << 63) | (fraction << 11))
    } else if exponent == 0 {
        if fraction == 0 {
            (0, 0)
        } else {
            // A subnormal double (fraction * 2^-1074) is a normal extended number:
            // mantissa * 2^(exponent - 16383 - 63) with the top mantissa bit set.
            let shift = fraction.leading_zeros();
            ((16383 + 63 - 1074 - shift) as u16, fraction << shift)
        }
    } else {
        (exponent + (16383 - 1023), (1_u64 << 63) | (fraction << 11))
    };
    out[..8].copy_from_slice(&mantissa.to_le_bytes());
    out[8..10].copy_from_slice(&(sign | exponent).to_le_bytes());
    out[10..16].fill(0);
}

/// Reads the x87 80-bit extended `long double` at `data` as the nearest `f64`.
#[cfg(target_arch = "x86_64")]
pub fn load_long_double(data: &[u8]) -> f64 {
    let mantissa = u64::from_le_bytes(data[..8].try_into().expect("8 bytes"));
    let top = u16::from_le_bytes(data[8..10].try_into().expect("2 bytes"));
    let negative = top & 0x8000 != 0;
    let exponent = i32::from(top & 0x7fff);
    let magnitude = if exponent == 0x7fff {
        if mantissa << 1 == 0 {
            f64::INFINITY
        } else {
            f64::NAN
        }
    } else if mantissa == 0 {
        0.0
    } else {
        // value = mantissa * 2^(exponent - 16383 - 63), rounded once by the conversion.
        let scale = exponent - 16383 - 63;
        let mut value = mantissa as f64;
        let mut remaining = scale;
        while remaining > 0 {
            let step = remaining.min(1000);
            value *= 2_f64.powi(step);
            remaining -= step;
        }
        while remaining < 0 {
            let step = remaining.max(-1000);
            value *= 2_f64.powi(step);
            remaining -= step;
        }
        value
    };
    if negative { -magnitude } else { magnitude }
}
