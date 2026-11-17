//! The simple-type accessors of `cfield.c`: one descriptor per type code, with the getter and
//! setter that move a Python value in and out of C memory (bit fields included).

use core::ffi::c_void;
use core::ptr;

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, TypeFlags, bytes, complex, int, number, string};

use super::ffi::{self, FfiType};

/// How a type code converts between Python and C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A fixed-width integer, bit fields supported.
    Int {
        /// Byte width: 1, 2, 4 or 8.
        bytes: u8,
        /// Sign-extends on reading.
        signed: bool,
    },
    /// `?`: C `bool`.
    Bool,
    /// `v`: `VARIANT_BOOL` (a `short`, `0xFFFF` for true).
    VariantBool,
    /// `c`: one byte character.
    Char,
    /// `u`: one `wchar_t` character.
    WChar,
    /// `f`: `float`.
    Float,
    /// `d`: `double`.
    Double,
    /// `g`: `long double`.
    LongDouble,
    /// `Zf`: `float complex`.
    ComplexFloat,
    /// `Zd`: `double complex`.
    ComplexDouble,
    /// `Zg`: `long double complex`.
    ComplexLongDouble,
    /// `s`: a NUL-padded byte string of fixed size.
    Str,
    /// `U`: a NUL-padded `wchar_t` string of fixed size.
    WStr,
    /// `z`: `char *`.
    CharP,
    /// `Z`: `wchar_t *`.
    WCharP,
    /// `P`: `void *`.
    VoidP,
    /// `O`: `PyObject *`.
    Object,
}

/// A predefined ctypes type: its code, libffi type and conversions.
#[derive(Debug)]
pub struct FieldDesc {
    /// The `_type_` code (`"i"`, `"Zd"`, …).
    pub code: &'static str,
    /// The libffi type (always static).
    pub ffi: fn() -> *mut FfiType,
    /// The conversion.
    pub kind: Kind,
    /// The byte-swapped variant, if the type has one (it decides `__ctype_be__`).
    pub swapped: Option<Kind>,
}

impl FieldDesc {
    /// `sizeof` the C type.
    pub fn size(&self) -> isize {
        // SAFETY: `ffi` returns one of libffi's static types.
        unsafe { (*(self.ffi)()).size as isize }
    }

    /// Alignment of the C type.
    pub fn align(&self) -> isize {
        // SAFETY: as in `size`.
        unsafe { isize::from((*(self.ffi)()).alignment as i16) }
    }
}

/// A getter/setter pair: a descriptor's native or byte-swapped conversion.
#[derive(Clone, Copy, Debug)]
pub struct Accessor {
    /// The descriptor.
    pub desc: &'static FieldDesc,
    /// The conversion (native or swapped).
    pub kind: Kind,
    /// True for the byte-swapped variant.
    pub swapped: bool,
}

impl Accessor {
    /// The native conversion of `desc`.
    pub const fn native(desc: &'static FieldDesc) -> Self {
        Self {
            desc,
            kind: desc.kind,
            swapped: false,
        }
    }

    /// The byte-swapped conversion of `desc`, if it has one.
    pub fn swapped(desc: &'static FieldDesc) -> Option<Self> {
        desc.swapped.map(|kind| Self {
            desc,
            kind,
            swapped: true,
        })
    }

    /// True when this is the native accessor of type code `code` (CPython compares the
    /// `getfunc` pointers).
    pub fn is_native(self, code: &str) -> bool {
        !self.swapped && self.desc.code == code
    }
}

macro_rules! ffi_of {
    ($name:ident) => {
        || ffi::ptr_of(&ffi::$name)
    };
}

const fn int(bytes: u8, signed: bool) -> Kind {
    Kind::Int { bytes, signed }
}

static DESCS: [FieldDesc; 25] = [
    FieldDesc {
        code: "b",
        ffi: ffi_of!(ffi_type_sint8),
        kind: int(1, true),
        swapped: Some(int(1, true)),
    },
    FieldDesc {
        code: "B",
        ffi: ffi_of!(ffi_type_uint8),
        kind: int(1, false),
        swapped: Some(int(1, false)),
    },
    FieldDesc {
        code: "h",
        ffi: ffi_of!(ffi_type_sint16),
        kind: int(2, true),
        swapped: Some(int(2, true)),
    },
    FieldDesc {
        code: "H",
        ffi: ffi_of!(ffi_type_uint16),
        kind: int(2, false),
        swapped: Some(int(2, false)),
    },
    FieldDesc {
        code: "i",
        ffi: ffi_of!(ffi_type_sint32),
        kind: int(4, true),
        swapped: Some(int(4, true)),
    },
    FieldDesc {
        code: "I",
        ffi: ffi_of!(ffi_type_uint32),
        kind: int(4, false),
        swapped: Some(int(4, false)),
    },
    FieldDesc {
        code: "l",
        ffi: ffi_of!(ffi_type_sint64),
        kind: int(8, true),
        swapped: Some(int(8, true)),
    },
    FieldDesc {
        code: "L",
        ffi: ffi_of!(ffi_type_uint64),
        kind: int(8, false),
        swapped: Some(int(8, false)),
    },
    FieldDesc {
        code: "q",
        ffi: ffi_of!(ffi_type_sint64),
        kind: int(8, true),
        swapped: Some(int(8, true)),
    },
    FieldDesc {
        code: "Q",
        ffi: ffi_of!(ffi_type_uint64),
        kind: int(8, false),
        swapped: Some(int(8, false)),
    },
    FieldDesc {
        code: "?",
        ffi: ffi_of!(ffi_type_uint8),
        kind: Kind::Bool,
        swapped: Some(int(1, false)),
    },
    FieldDesc {
        code: "v",
        ffi: ffi_of!(ffi_type_sint16),
        kind: Kind::VariantBool,
        swapped: None,
    },
    FieldDesc {
        code: "c",
        ffi: ffi_of!(ffi_type_sint8),
        kind: Kind::Char,
        swapped: None,
    },
    FieldDesc {
        code: "u",
        ffi: ffi_of!(ffi_type_sint32),
        kind: Kind::WChar,
        swapped: None,
    },
    FieldDesc {
        code: "f",
        ffi: ffi_of!(ffi_type_float),
        kind: Kind::Float,
        swapped: Some(Kind::Float),
    },
    FieldDesc {
        code: "d",
        ffi: ffi_of!(ffi_type_double),
        kind: Kind::Double,
        swapped: Some(Kind::Double),
    },
    FieldDesc {
        code: "g",
        ffi: ffi_of!(ffi_type_longdouble),
        kind: Kind::LongDouble,
        swapped: None,
    },
    FieldDesc {
        code: "Zf",
        ffi: ffi_of!(ffi_type_complex_float),
        kind: Kind::ComplexFloat,
        swapped: Some(Kind::ComplexFloat),
    },
    FieldDesc {
        code: "Zd",
        ffi: ffi_of!(ffi_type_complex_double),
        kind: Kind::ComplexDouble,
        swapped: Some(Kind::ComplexDouble),
    },
    FieldDesc {
        code: "Zg",
        ffi: ffi_of!(ffi_type_complex_longdouble),
        kind: Kind::ComplexLongDouble,
        swapped: None,
    },
    FieldDesc {
        code: "s",
        ffi: ffi_of!(ffi_type_pointer),
        kind: Kind::Str,
        swapped: None,
    },
    FieldDesc {
        code: "U",
        ffi: ffi_of!(ffi_type_pointer),
        kind: Kind::WStr,
        swapped: None,
    },
    FieldDesc {
        code: "z",
        ffi: ffi_of!(ffi_type_pointer),
        kind: Kind::CharP,
        swapped: None,
    },
    FieldDesc {
        code: "Z",
        ffi: ffi_of!(ffi_type_pointer),
        kind: Kind::WCharP,
        swapped: None,
    },
    FieldDesc {
        code: "P",
        ffi: ffi_of!(ffi_type_pointer),
        kind: Kind::VoidP,
        swapped: None,
    },
];

static OBJECT: FieldDesc = FieldDesc {
    code: "O",
    ffi: ffi_of!(ffi_type_pointer),
    kind: Kind::Object,
    swapped: None,
};

/// The single-character simple type codes, in CPython's order (for error messages).
pub const SIMPLE_TYPE_CHARS: &str = "cbBhHiIlLdfuzZqQPOv?g";

/// The complex simple type codes (for error messages).
pub const COMPLEX_TYPE_FORMATS: &str = "'Zf', 'Zd', 'Zg'";

/// The descriptor of type code `code` (`_ctypes_get_fielddesc`).
pub fn lookup(code: &str) -> Option<&'static FieldDesc> {
    if code == "O" {
        return Some(&OBJECT);
    }
    DESCS.iter().find(|desc| desc.code == code)
}

/// The descriptor of type code `code`, which must exist.
pub fn known(code: &str) -> &'static FieldDesc {
    lookup(code).expect("a predefined type code")
}

/// The number of bits of a packed bit-field size (`NUM_BITS`).
const fn num_bits(size: isize) -> u32 {
    (size >> 16) as u32
}

/// The low bit of a packed bit-field size (`LOW_BIT`).
const fn low_bit(size: isize) -> u32 {
    (size & 0xFFFF) as u32
}

/// `PyLong_Check`.
pub fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// The low 64 bits of an int, two's complement (`PyLong_AsUnsignedLongLongMask` of an int).
pub fn int_mask(value: Value) -> u64 {
    if value.is_int_or_bool() {
        return value.as_int() as u64;
    }
    let low = int::with_big(value, |integer| {
        integer.iter_u64_digits().next().unwrap_or(0)
    });
    if int::is_negative(value) {
        low.wrapping_neg()
    } else {
        low
    }
}

/// The low 64 bits of `value.__index__()` (`PyLong_AsNativeBytes` with `ALLOW_INDEX`).
fn index_mask(rt: &mut Rt, value: Value) -> PyResult<u64> {
    if value.is_int_or_bool() {
        return Ok(value.as_int() as u64);
    }
    let exact = number::index(rt, value)?;
    Ok(int_mask(exact))
}

/// An int from an unsigned 64-bit word.
pub fn from_u64(rt: &mut Rt, value: u64) -> PyResult<Value> {
    int::from_i128(rt, i128::from(value))
}

/// Reads `width` bytes at `ptr` as a native-endian unsigned word.
///
/// # Safety
/// `ptr` is readable for `width` bytes.
unsafe fn read_word(ptr: *const u8, width: usize) -> u64 {
    let mut buffer = [0_u8; 8];
    // SAFETY: caller contract; the destination has 8 bytes.
    unsafe { ptr::copy_nonoverlapping(ptr, buffer.as_mut_ptr(), width) };
    match width {
        1 => u64::from(buffer[0]),
        2 => u64::from(u16::from_ne_bytes([buffer[0], buffer[1]])),
        4 => u64::from(u32::from_ne_bytes([
            buffer[0], buffer[1], buffer[2], buffer[3],
        ])),
        _ => u64::from_ne_bytes(buffer),
    }
}

/// Writes the low `width` bytes of `value` at `ptr`, native-endian.
///
/// # Safety
/// `ptr` is writable for `width` bytes.
unsafe fn write_word(ptr: *mut u8, width: usize, value: u64) {
    let bytes8;
    let bytes4;
    let bytes2;
    let source: &[u8] = match width {
        1 => &[value as u8][..],
        2 => {
            bytes2 = (value as u16).to_ne_bytes();
            &bytes2
        }
        4 => {
            bytes4 = (value as u32).to_ne_bytes();
            &bytes4
        }
        _ => {
            bytes8 = value.to_ne_bytes();
            &bytes8
        }
    };
    // SAFETY: caller contract.
    unsafe { ptr::copy_nonoverlapping(source.as_ptr(), ptr, width) };
}

/// Reverses the byte order of the low `width` bytes of `value`.
const fn swap_word(value: u64, width: usize) -> u64 {
    match width {
        1 => value,
        2 => (value as u16).swap_bytes() as u64,
        4 => (value as u32).swap_bytes() as u64,
        _ => value.swap_bytes(),
    }
}

/// `BIT_MASK`: the low `bits` bits set.
const fn bit_mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1_u64 << bits) - 1
    }
}

/// `SET`: `field` with the bit field described by `size` replaced by `value`.
const fn set_bits(field: u64, value: u64, size: isize, width: usize) -> u64 {
    let bits = num_bits(size);
    if bits == 0 {
        return value & bit_mask(width as u32 * 8);
    }
    let mask = bit_mask(bits);
    let low = low_bit(size);
    (field & !(mask << low)) | ((value & mask) << low)
}

/// `GET_BITFIELD` on a `width`-byte word, sign-extending when `signed`.
const fn get_bits(word: u64, size: isize, width: usize, signed: bool) -> i128 {
    let (bits, low) = match num_bits(size) {
        0 => (width as u32 * 8, 0),
        bits => (bits, low_bit(size)),
    };
    let field = (word >> low) & bit_mask(bits);
    if !signed {
        return field as i128;
    }
    if bits < 64 && (field >> (bits - 1)) & 1 == 1 {
        (field | !bit_mask(bits)) as i64 as i128
    } else {
        field as i64 as i128
    }
}

/// A pointer to the address `address` (an integer from Python or C).
pub const fn address(address: u64) -> *mut u8 {
    ptr::with_exposed_provenance_mut(address as usize)
}

fn type_error(rt: &mut Rt, message: String) -> objects::Raised {
    rt.raise(Exc::TypeError, message)
}

/// The values of a `wchar_t` buffer as a `str` (`PyUnicode_FromWideChar`).
pub fn wide_to_str(rt: &mut Rt, units: &[i32]) -> PyResult<Value> {
    let mut points = Vec::with_capacity(units.len());
    for &unit in units {
        let point = unit as u32;
        if point > 0x10_FFFF {
            return Err(rt.raise(
                Exc::ValueError,
                format!("character U+{point:x} is not in range [U+0000; U+10ffff]"),
            ));
        }
        points.push(point);
    }
    string::from_code_points(rt, &points)
}

/// Reads `len` `wchar_t` units at `ptr`.
///
/// # Safety
/// `ptr` is readable for `len` units.
pub unsafe fn read_wide(ptr: *const u8, len: usize) -> Vec<i32> {
    (0..len)
        .map(|index| {
            let mut unit = [0_u8; 4];
            // SAFETY: caller contract.
            unsafe { ptr::copy_nonoverlapping(ptr.add(index * 4), unit.as_mut_ptr(), 4) };
            i32::from_ne_bytes(unit)
        })
        .collect()
}

/// The code points of a `str` (`PyUnicode_AsWideChar` without a terminator).
pub fn str_units(text: Gc<string::Str>) -> Vec<i32> {
    string::code_points(text)
        .map(|point| point as i32)
        .collect()
}

/// Writes `units` as `wchar_t` values at `ptr`.
///
/// # Safety
/// `ptr` is writable for `units.len()` units.
pub unsafe fn write_wide(ptr: *mut u8, units: &[i32]) {
    for (index, unit) in units.iter().enumerate() {
        // SAFETY: caller contract.
        unsafe { ptr::copy_nonoverlapping(unit.to_ne_bytes().as_ptr(), ptr.add(index * 4), 4) };
    }
}

/// Length of the NUL-terminated `wchar_t` string at `ptr`.
///
/// # Safety
/// `ptr` points to a NUL-terminated `wchar_t` string.
pub const unsafe fn wide_len(ptr: *const u8) -> usize {
    let mut len = 0;
    // SAFETY: caller contract: every unit up to the terminator is readable.
    while unsafe { ptr.add(len * 4).cast::<i32>().read_unaligned() } != 0 {
        len += 1;
    }
    len
}

/// Reads the pointer stored at `ptr`.
///
/// # Safety
/// `ptr` is readable for a pointer.
pub const unsafe fn read_pointer(ptr: *const u8) -> *mut u8 {
    // SAFETY: caller contract; the memory may be unaligned.
    unsafe { ptr.cast::<*mut u8>().read_unaligned() }
}

/// Stores a pointer at `ptr`.
///
/// # Safety
/// `ptr` is writable for a pointer.
pub const unsafe fn write_pointer(ptr: *mut u8, value: *mut u8) {
    // SAFETY: caller contract; the memory may be unaligned.
    unsafe { ptr.cast::<*mut u8>().write_unaligned(value) };
}

/// Reads `N` bytes at `ptr`.
///
/// # Safety
/// `ptr` is readable for `N` bytes.
unsafe fn read_array<const N: usize>(ptr: *const u8) -> [u8; N] {
    let mut out = [0_u8; N];
    // SAFETY: caller contract.
    unsafe { ptr::copy_nonoverlapping(ptr, out.as_mut_ptr(), N) };
    out
}

/// Writes `data` at `ptr`.
///
/// # Safety
/// `ptr` is writable for `data.len()` bytes.
const unsafe fn write_bytes(ptr: *mut u8, data: &[u8]) {
    // SAFETY: caller contract.
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
}

/// Converts the C value at `ptr` to Python (`GETFUNC`). `size` is the byte size, or the
/// packed bit-field description for integer fields, or the buffer size for `s`/`U`.
///
/// # Safety
/// `ptr` is readable for the C type's size (or `size` bytes for `s`/`U`).
pub unsafe fn get(rt: &mut Rt, accessor: Accessor, ptr: *const u8, size: isize) -> PyResult<Value> {
    let swapped = accessor.swapped;
    match accessor.kind {
        Kind::Int { bytes, signed } => {
            let width = usize::from(bytes);
            // SAFETY: caller contract.
            let mut word = unsafe { read_word(ptr, width) };
            if swapped {
                word = swap_word(word, width);
            }
            let value = get_bits(word, size, width, signed);
            int::from_i128(rt, value)
        }
        Kind::Bool => {
            // SAFETY: caller contract.
            Ok(Value::from_bool(unsafe { *ptr } != 0))
        }
        Kind::VariantBool => {
            // SAFETY: caller contract.
            let word = unsafe { read_word(ptr, 2) };
            Ok(Value::from_bool(word != 0))
        }
        Kind::Char => {
            // SAFETY: caller contract.
            let byte = unsafe { *ptr };
            bytes::from_bytes(rt, &[byte])
        }
        Kind::WChar => {
            // SAFETY: caller contract.
            let units = unsafe { read_wide(ptr, 1) };
            wide_to_str(rt, &units)
        }
        Kind::Float => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<4>(ptr) };
            let value = if swapped {
                f32::from_bits(u32::from_ne_bytes(data).swap_bytes())
            } else {
                f32::from_ne_bytes(data)
            };
            Ok(Value::from_f64(f64::from(value)))
        }
        Kind::Double => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<8>(ptr) };
            let value = if swapped {
                f64::from_bits(u64::from_ne_bytes(data).swap_bytes())
            } else {
                f64::from_ne_bytes(data)
            };
            Ok(Value::from_f64(value))
        }
        Kind::LongDouble => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<{ ffi::LONG_DOUBLE_SIZE }>(ptr) };
            Ok(Value::from_f64(ffi::load_long_double(&data)))
        }
        Kind::ComplexFloat => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<8>(ptr) };
            let part = |index: usize| {
                let word =
                    u32::from_ne_bytes(data[index * 4..index * 4 + 4].try_into().expect("4 bytes"));
                f64::from(f32::from_bits(if swapped {
                    word.swap_bytes()
                } else {
                    word
                }))
            };
            complex::new(rt, part(0), part(1))
        }
        Kind::ComplexDouble => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<16>(ptr) };
            let part = |index: usize| {
                let word =
                    u64::from_ne_bytes(data[index * 8..index * 8 + 8].try_into().expect("8 bytes"));
                f64::from_bits(if swapped { word.swap_bytes() } else { word })
            };
            complex::new(rt, part(0), part(1))
        }
        Kind::ComplexLongDouble => {
            // SAFETY: caller contract.
            let data = unsafe { read_array::<{ 2 * ffi::LONG_DOUBLE_SIZE }>(ptr) };
            let real = ffi::load_long_double(&data[..ffi::LONG_DOUBLE_SIZE]);
            let imag = ffi::load_long_double(&data[ffi::LONG_DOUBLE_SIZE..]);
            complex::new(rt, real, imag)
        }
        Kind::Str => {
            let size = size.max(0) as usize;
            // SAFETY: caller contract: `size` bytes are readable.
            let data = unsafe { core::slice::from_raw_parts(ptr, size) };
            let end = data.iter().position(|&byte| byte == 0).unwrap_or(size);
            bytes::from_bytes(rt, &data[..end])
        }
        Kind::WStr => {
            let units = (size.max(0) as usize) / 4;
            // SAFETY: caller contract: `size` bytes are readable.
            let data = unsafe { read_wide(ptr, units) };
            let end = data.iter().position(|&unit| unit == 0).unwrap_or(units);
            wide_to_str(rt, &data[..end])
        }
        Kind::CharP => {
            // SAFETY: caller contract.
            let pointer = unsafe { read_pointer(ptr) };
            if pointer.is_null() {
                return Ok(Value::NONE);
            }
            // SAFETY: a non-null `char *` field points to a NUL-terminated string (as C trusts).
            let text = unsafe { core::ffi::CStr::from_ptr(pointer.cast()) };
            bytes::from_bytes(rt, text.to_bytes())
        }
        Kind::WCharP => {
            // SAFETY: caller contract.
            let pointer = unsafe { read_pointer(ptr) };
            if pointer.is_null() {
                return Ok(Value::NONE);
            }
            // SAFETY: a non-null `wchar_t *` field points to a NUL-terminated string.
            let units = unsafe { read_wide(pointer, wide_len(pointer)) };
            wide_to_str(rt, &units)
        }
        Kind::VoidP => {
            // SAFETY: caller contract.
            let pointer = unsafe { read_pointer(ptr) };
            if pointer.is_null() {
                return Ok(Value::NONE);
            }
            from_u64(rt, pointer.addr() as u64)
        }
        Kind::Object => {
            // SAFETY: caller contract.
            let pointer = unsafe { read_pointer(ptr) };
            super::object_from_pointer(rt, pointer.cast::<c_void>())
        }
    }
}

/// Stores `value` into the C memory at `ptr` (`SETFUNC`); returns the object the owner must
/// keep alive for the stored data to stay valid (`None` when nothing).
///
/// # Safety
/// `ptr` is writable for the C type's size (or `size` bytes for `s`/`U`).
pub unsafe fn set(
    rt: &mut Rt,
    accessor: Accessor,
    ptr: *mut u8,
    value: Value,
    size: isize,
) -> PyResult<Value> {
    let swapped = accessor.swapped;
    match accessor.kind {
        Kind::Int { bytes, .. } => {
            let width = usize::from(bytes);
            let bits = index_mask(rt, value)?;
            // SAFETY: caller contract.
            let previous = unsafe { read_word(ptr, width) };
            let stored = if swapped {
                swap_word(
                    set_bits(swap_word(previous, width), bits, size, width),
                    width,
                )
            } else {
                set_bits(previous, bits, size, width)
            };
            // SAFETY: caller contract.
            unsafe { write_word(ptr, width, stored) };
            Ok(Value::NONE)
        }
        Kind::Bool => {
            let truth = number::truthy(rt, value)?;
            // SAFETY: caller contract.
            unsafe { *ptr = u8::from(truth) };
            Ok(Value::NONE)
        }
        Kind::VariantBool => {
            let truth = number::truthy(rt, value)?;
            // SAFETY: caller contract.
            unsafe { write_word(ptr, 2, if truth { 0xFFFF } else { 0 }) };
            Ok(Value::NONE)
        }
        Kind::Char => {
            let byte = char_value(rt, value)?;
            // SAFETY: caller contract.
            unsafe { *ptr = byte };
            Ok(Value::NONE)
        }
        Kind::WChar => {
            let Some(text) = Gc::<string::Str>::downcast(value) else {
                return Err(type_error(
                    rt,
                    format!(
                        "a unicode character expected, not instance of {}",
                        rt.type_name(value)
                    ),
                ));
            };
            let length = string::len(text);
            if length != 1 {
                return Err(type_error(
                    rt,
                    format!("a unicode character expected, not a string of length {length}"),
                ));
            }
            let units = str_units(text);
            // SAFETY: caller contract.
            unsafe { write_wide(ptr, &units) };
            Ok(Value::NONE)
        }
        Kind::Float => {
            let number = number::as_f64(rt, value)?;
            let single = number as f32;
            if swapped && number.is_finite() && single.is_infinite() {
                return Err(rt.raise(Exc::OverflowError, "float too large to pack with f format"));
            }
            let data = if swapped {
                single.to_bits().swap_bytes().to_ne_bytes()
            } else {
                single.to_ne_bytes()
            };
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::Double => {
            let number = number::as_f64(rt, value)?;
            let data = if swapped {
                number.to_bits().swap_bytes().to_ne_bytes()
            } else {
                number.to_ne_bytes()
            };
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::LongDouble => {
            let number = number::as_f64(rt, value)?;
            let mut data = [0_u8; ffi::LONG_DOUBLE_SIZE];
            ffi::store_long_double(&mut data, number);
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::ComplexFloat => {
            let (real, imag) = complex::as_c_complex(rt, value)?;
            let mut data = [0_u8; 8];
            for (index, part) in [real, imag].into_iter().enumerate() {
                let single = part as f32;
                if swapped && part.is_finite() && single.is_infinite() {
                    return Err(
                        rt.raise(Exc::OverflowError, "float too large to pack with f format")
                    );
                }
                let word = if swapped {
                    single.to_bits().swap_bytes()
                } else {
                    single.to_bits()
                };
                data[index * 4..index * 4 + 4].copy_from_slice(&word.to_ne_bytes());
            }
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::ComplexDouble => {
            let (real, imag) = complex::as_c_complex(rt, value)?;
            let mut data = [0_u8; 16];
            for (index, part) in [real, imag].into_iter().enumerate() {
                let word = if swapped {
                    part.to_bits().swap_bytes()
                } else {
                    part.to_bits()
                };
                data[index * 8..index * 8 + 8].copy_from_slice(&word.to_ne_bytes());
            }
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::ComplexLongDouble => {
            let (real, imag) = complex::as_c_complex(rt, value)?;
            let mut data = [0_u8; 2 * ffi::LONG_DOUBLE_SIZE];
            ffi::store_long_double(&mut data[..ffi::LONG_DOUBLE_SIZE], real);
            ffi::store_long_double(&mut data[ffi::LONG_DOUBLE_SIZE..], imag);
            // SAFETY: caller contract.
            unsafe { write_bytes(ptr, &data) };
            Ok(Value::NONE)
        }
        Kind::Str => {
            let Some(object) = Gc::<bytes::Bytes>::downcast(value) else {
                return Err(type_error(
                    rt,
                    format!("expected bytes, {} found", rt.type_name(value)),
                ));
            };
            let data = bytes::as_bytes(&object);
            // bpo-39593: the string ends at its first NUL.
            let mut count = data
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(data.len());
            let length = size.max(0) as usize;
            if count < length {
                // Copy the terminating NUL too when there is room for it.
                count += 1;
            } else if count > length {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("bytes too long ({count}, maximum length {length})"),
                ));
            }
            // SAFETY: `bytes` objects are NUL-terminated, so `count` bytes are readable; the
            // caller made `size` bytes writable.
            unsafe { ptr::copy_nonoverlapping(bytes::data_ptr(object), ptr, count) };
            Ok(Value::NONE)
        }
        Kind::WStr => {
            let Some(text) = Gc::<string::Str>::downcast(value) else {
                return Err(type_error(
                    rt,
                    format!(
                        "unicode string expected instead of {} instance",
                        rt.type_name(value)
                    ),
                ));
            };
            let length = (size.max(0) as usize) / 4;
            let mut units = str_units(text);
            if units.len() > length {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("string too long ({}, maximum length {length})", units.len()),
                ));
            }
            if units.len() < length {
                units.push(0);
            }
            // SAFETY: caller contract: `size` bytes are writable.
            unsafe { write_wide(ptr, &units) };
            Ok(value)
        }
        Kind::CharP => {
            if value.is_none() {
                // SAFETY: caller contract.
                unsafe { write_pointer(ptr, ptr::null_mut()) };
                return Ok(value);
            }
            if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
                // SAFETY: caller contract; the bytes payload is NUL-terminated and stays put
                // while the returned keep-alive object lives.
                unsafe { write_pointer(ptr, bytes::data_ptr(data)) };
                return Ok(value);
            }
            if is_int(rt, value) {
                // SAFETY: caller contract.
                unsafe { write_pointer(ptr, address(int_mask(value))) };
                return Ok(Value::NONE);
            }
            Err(type_error(
                rt,
                format!(
                    "bytes or integer address expected instead of {} instance",
                    rt.type_name(value)
                ),
            ))
        }
        Kind::WCharP => {
            if value.is_none() {
                // SAFETY: caller contract.
                unsafe { write_pointer(ptr, ptr::null_mut()) };
                return Ok(value);
            }
            if is_int(rt, value) {
                // SAFETY: caller contract.
                unsafe { write_pointer(ptr, address(int_mask(value))) };
                return Ok(Value::NONE);
            }
            let Some(text) = Gc::<string::Str>::downcast(value) else {
                return Err(type_error(
                    rt,
                    format!(
                        "unicode string or integer address expected instead of {} instance",
                        rt.type_name(value)
                    ),
                ));
            };
            let mut units = str_units(text);
            units.push(0);
            let (keep, buffer) = super::memory::new_block(rt, units.len() * 4)?;
            // SAFETY: the fresh block holds `units.len()` units.
            unsafe { write_wide(buffer, &units) };
            // SAFETY: caller contract; the block lives while `keep` does.
            unsafe { write_pointer(ptr, buffer) };
            Ok(keep)
        }
        Kind::VoidP => {
            if value.is_none() {
                // SAFETY: caller contract.
                unsafe { write_pointer(ptr, ptr::null_mut()) };
                return Ok(Value::NONE);
            }
            if !is_int(rt, value) {
                return Err(rt.raise(Exc::TypeError, "cannot be converted to pointer"));
            }
            // SAFETY: caller contract.
            unsafe { write_pointer(ptr, address(int_mask(value))) };
            Ok(Value::NONE)
        }
        Kind::Object => {
            let pointer = super::object_to_pointer(rt, value)?;
            // SAFETY: caller contract.
            unsafe { write_pointer(ptr, pointer.cast()) };
            Ok(value)
        }
    }
}

/// The byte a `c` value stores (`c_set`).
fn char_value(rt: &mut Rt, value: Value) -> PyResult<u8> {
    if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        let data = bytes::as_bytes(&data);
        if data.len() != 1 {
            return Err(type_error(
                rt,
                format!(
                    "one character bytes, bytearray, or an integer in range(256) expected, not bytes of length {}",
                    data.len()
                ),
            ));
        }
        return Ok(data[0]);
    }
    if rt.has_type_flags(value, TypeFlags::BYTEARRAY_SUBCLASS) {
        let data = bytes::as_vec(value).unwrap_or_default();
        if data.len() != 1 {
            return Err(type_error(
                rt,
                format!(
                    "one character bytes, bytearray, or an integer in range(256) expected, not bytearray of length {}",
                    data.len()
                ),
            ));
        }
        return Ok(data[0]);
    }
    if is_int(rt, value) {
        let small = if value.is_int_or_bool() {
            Some(value.as_int())
        } else {
            int::to_i64(value)
        };
        return match small {
            Some(byte @ 0..=255) => Ok(byte as u8),
            _ => Err(rt.raise(Exc::TypeError, "integer not in range(256)")),
        };
    }
    Err(type_error(
        rt,
        format!(
            "one character bytes, bytearray, or an integer in range(256) expected, not {}",
            rt.type_name(value)
        ),
    ))
}
