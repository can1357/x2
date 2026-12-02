//! `array`: typed, compact arrays of numbers and characters (`array.array`) with CPython
//! 3.15's typecodes (16-bit floats `e`, complex `Zf`/`Zd`), conversions, error messages,
//! pickling and buffer export.
//!
//! Elements are stored native-endian in an `Rc`-shared byte vector; a buffer export pins it
//! with an [`ExportCounter`] lease, so resizing while exported raises `BufferError` and the
//! storage outlives the array while a view holds it.

use core::cell::{Cell, RefCell};
use core::cmp::Ordering;
use core::ffi::CStr;
use core::hint::cold_path;
use core::ptr;
use std::rc::Rc;

use abi::{Value, rooted};
use gc::Tracer;
use objects::buffer::{
    BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs, CountedContiguousParts,
    ExportCounter,
};
use objects::slice::Slice;
use objects::string::Str;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type, TypeFlags,
    attribute, buffer, bytes, call, compare, container, int, intern, list, native, number, repr,
    slice, string, tuple,
};
use vm::{TypeKey, VmThread};

/// Registry identity of `array.array`.
pub static ARRAY_TYPE: TypeKey = TypeKey::new("array.array");
/// Registry identity of `array.arrayiterator`.
pub static ITERATOR_TYPE: TypeKey = TypeKey::new("array.arrayiterator");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Signed,
    Unsigned,
    /// IEEE floats of 2 (`e`), 4 or 8 bytes.
    Float,
    Char,
    /// A pair of IEEE floats (real, imaginary) of 4 (`Zf`) or 8 (`Zd`) bytes each.
    Complex,
}

/// One typecode: its name, item size and element kind.
#[derive(Clone, Copy, Debug)]
struct Code {
    name: &'static CStr,
    size: usize,
    kind: Kind,
}

/// Every typecode, in the order of `array.typecodes`.
const CODES: [Code; 17] = [
    Code {
        name: c"b",
        size: 1,
        kind: Kind::Signed,
    },
    Code {
        name: c"B",
        size: 1,
        kind: Kind::Unsigned,
    },
    Code {
        name: c"u",
        size: 4,
        kind: Kind::Char,
    },
    Code {
        name: c"w",
        size: 4,
        kind: Kind::Char,
    },
    Code {
        name: c"h",
        size: 2,
        kind: Kind::Signed,
    },
    Code {
        name: c"H",
        size: 2,
        kind: Kind::Unsigned,
    },
    Code {
        name: c"i",
        size: 4,
        kind: Kind::Signed,
    },
    Code {
        name: c"I",
        size: 4,
        kind: Kind::Unsigned,
    },
    Code {
        name: c"l",
        size: 8,
        kind: Kind::Signed,
    },
    Code {
        name: c"L",
        size: 8,
        kind: Kind::Unsigned,
    },
    Code {
        name: c"q",
        size: 8,
        kind: Kind::Signed,
    },
    Code {
        name: c"Q",
        size: 8,
        kind: Kind::Unsigned,
    },
    Code {
        name: c"e",
        size: 2,
        kind: Kind::Float,
    },
    Code {
        name: c"f",
        size: 4,
        kind: Kind::Float,
    },
    Code {
        name: c"d",
        size: 8,
        kind: Kind::Float,
    },
    Code {
        name: c"Zf",
        size: 8,
        kind: Kind::Complex,
    },
    Code {
        name: c"Zd",
        size: 16,
        kind: Kind::Complex,
    },
];

/// The bytes of one item, large enough for `Zd`.
type Word = [u8; 16];

fn code_of(name: &str) -> Option<Code> {
    CODES.iter().copied().find(|code| code.name() == name)
}

impl Code {
    fn is_i64(self) -> bool {
        self.size == size_of::<i64>() && self.kind == Kind::Signed
    }

    const fn is_char(self) -> bool {
        matches!(self.kind, Kind::Char)
    }

    fn same(self, other: Self) -> bool {
        self.name == other.name
    }

    const fn name(self) -> &'static str {
        // SAFETY: every typecode in CODES is ASCII.
        unsafe { core::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    /// The `struct`/memoryview format of exported items (`u` exports as `w`).
    const fn format(self) -> &'static CStr {
        if self.is_char() { c"w" } else { self.name }
    }

    /// CPython's machine format code of this typecode on a little-endian host.
    const fn mformat(self) -> i64 {
        match (self.kind, self.size) {
            (Kind::Unsigned, 1) => 0,
            (Kind::Signed, 1) => 1,
            (Kind::Unsigned, 2) => 2,
            (Kind::Signed, 2) => 4,
            (Kind::Unsigned, 4) => 6,
            (Kind::Signed, 4) => 8,
            (Kind::Unsigned, _) => 10,
            (Kind::Signed, _) => 12,
            (Kind::Float, 2) => 26,
            (Kind::Float, 4) => 14,
            (Kind::Float, _) => 16,
            (Kind::Char, _) => 20,
            (Kind::Complex, 8) => 22,
            (Kind::Complex, _) => 24,
        }
    }
}

/// `PyFloat_Unpack2`: the exact value of an IEEE 754 binary16.
fn unpack_half(bits: u16) -> f64 {
    let negative = bits & 0x8000 != 0;
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = u64::from(bits & 0x3ff);
    if exponent == 0x1f {
        if fraction == 0 {
            return if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        // The payload moves to the top of the double's fraction.
        let sign = if negative {
            0xfff0_0000_0000_0000
        } else {
            0x7ff0_0000_0000_0000
        };
        return f64::from_bits(sign + (fraction << 42));
    }
    let mut value = fraction as f64 / 1024.0;
    let scale = if exponent == 0 {
        -14
    } else {
        value += 1.0;
        exponent - 15
    };
    value *= 2f64.powi(scale);
    if negative { -value } else { value }
}

/// `PyFloat_Pack2`: `value` rounded half-even to binary16, `None` when it is too large.
fn pack_half(value: f64) -> Option<u16> {
    let sign = u16::from(value.is_sign_negative());
    if value == 0.0 {
        return Some(sign << 15);
    }
    if value.is_infinite() {
        return Some((sign << 15) | (0x1f << 10));
    }
    if value.is_nan() {
        let payload = ((value.to_bits() & 0x000f_fc00_0000_0000) >> 42) as u16;
        return Some((sign << 15) | (0x1f << 10) | payload);
    }
    // frexp gives f in [0.5, 1); normalized to [1, 2) the exponent is one less.
    let (f, exponent) = frexp(value.abs());
    let (f, exponent) = (f * 2.0, exponent - 1);
    if exponent >= 16 {
        return None;
    }
    let (mut biased, mut f) = if exponent < -25 {
        (0, 0.0)
    } else if exponent < -14 {
        (0, f * 2f64.powi(14 + exponent))
    } else {
        (exponent + 15, f - 1.0)
    };
    f *= 1024.0;
    let mut bits = f as u16;
    let rest = f - f64::from(bits);
    if rest > 0.5 || (rest == 0.5 && bits % 2 == 1) {
        bits += 1;
        if bits == 1024 {
            bits = 0;
            biased += 1;
            if biased == 31 {
                return None;
            }
        }
    }
    Some(bits | ((biased as u16) << 10) | (sign << 15))
}

/// `frexp` of a positive finite `value`: `(f, e)` with `value == f * 2**e`, `f` in `[0.5, 1)`.
fn frexp(value: f64) -> (f64, i32) {
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    if exponent == 0 {
        let (f, e) = frexp(value * 2f64.powi(64));
        return (f, e - 64);
    }
    let f = f64::from_bits((bits & !(0x7ff << 52)) | (1022 << 52));
    (f, exponent - 1022)
}

fn half_overflow(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::OverflowError, "float too large to pack with e format")
}

/// One element, decoded.
#[derive(Clone, Copy, Debug)]
enum Elem {
    Int(i128),
    Float(f64),
    Char(u32),
    Complex(f64, f64),
}

fn read(code: Code, data: &[u8], index: usize) -> Elem {
    let raw = &data[index * code.size..][..code.size];
    match code.kind {
        Kind::Complex => {
            let (real, imag) = raw.split_at(code.size / 2);
            return Elem::Complex(component(real), component(imag));
        }
        Kind::Float if code.size == 2 => {
            return Elem::Float(unpack_half(u16::from_ne_bytes([raw[0], raw[1]])));
        }
        _ => {}
    }
    let mut word = [0u8; 8];
    word[..code.size].copy_from_slice(raw);
    let bits = u64::from_ne_bytes(word);
    match code.kind {
        Kind::Unsigned => Elem::Int(i128::from(bits)),
        Kind::Signed => {
            let shift = 64 - 8 * code.size as u32;
            Elem::Int(i128::from(((bits << shift) as i64) >> shift))
        }
        Kind::Float if code.size == 4 => Elem::Float(f64::from(f32::from_ne_bytes([
            raw[0], raw[1], raw[2], raw[3],
        ]))),
        Kind::Float => Elem::Float(f64::from_ne_bytes(word)),
        Kind::Char => Elem::Char(bits as u32),
        Kind::Complex => unreachable!("complex items are decoded above"),
    }
}

/// One native-endian component of a complex item: a C `float` or `double`.
fn component(raw: &[u8]) -> f64 {
    match raw.len() {
        4 => f64::from(f32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]])),
        _ => f64::from_ne_bytes([
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
        ]),
    }
}

/// Stores a float as `size` native-endian bytes (`e`, `f` or `d`); `None` when it does
/// not fit a 16-bit float.
fn store_float(target: &mut [u8], value: f64) -> Option<()> {
    match target.len() {
        2 => target.copy_from_slice(&pack_half(value)?.to_ne_bytes()),
        4 => target.copy_from_slice(&(value as f32).to_ne_bytes()),
        _ => target.copy_from_slice(&value.to_ne_bytes()),
    }
    Some(())
}

/// The bytes of `elem` as an item of `code`; `None` for a float too large for `e`.
fn encode_elem(code: Code, elem: Elem) -> Option<Word> {
    let mut word = [0u8; 16];
    match elem {
        Elem::Int(value) => {
            word[..code.size].copy_from_slice(&value.to_ne_bytes()[..code.size]);
        }
        Elem::Float(value) => store_float(&mut word[..code.size], value)?,
        Elem::Char(point) => word[..4].copy_from_slice(&point.to_ne_bytes()),
        Elem::Complex(real, imag) => {
            let half = code.size / 2;
            store_float(&mut word[..half], real)?;
            store_float(&mut word[half..code.size], imag)?;
        }
    }
    Some(word)
}

fn char_value(rt: &mut Rt, point: u32) -> PyResult<Value> {
    if point > 0x10_ffff {
        return Err(rt.raise(
            Exc::ValueError,
            format!("character U+{point:x} is not in range [U+0000; U+10ffff]"),
        ));
    }
    string::from_code_points(rt, &[point])
}

#[inline]
fn elem_value(rt: &mut Rt, elem: Elem) -> PyResult<Value> {
    match elem {
        Elem::Int(value) => int::from_i128(rt, value),
        Elem::Float(value) => Ok(Value::from_f64(value)),
        Elem::Char(point) => char_value(rt, point),
        Elem::Complex(real, imag) => objects::complex::new(rt, real, imag),
    }
}

/// The exact integer value of an `int` (after `__index__`), when it fits `i128`.
fn int_i128(value: Value) -> Option<i128> {
    if let Some(small) = int::to_i64(value) {
        return Some(i128::from(small));
    }
    int::with_big(value, |integer| {
        let mut digits = integer.iter_u64_digits();
        let low = digits.next().unwrap_or(0);
        let high = digits.next().unwrap_or(0);
        if digits.next().is_some() || high >> 63 != 0 {
            return None;
        }
        let magnitude = i128::from(high) << 64 | i128::from(low);
        Some(if integer.sign() == num_bigint::Sign::Minus {
            -magnitude
        } else {
            magnitude
        })
    })
}

fn overflow(rt: &mut Rt, message: &str) -> objects::Raised {
    rt.raise(Exc::OverflowError, message.to_owned())
}

/// `PyLong_AsLong` of an index: the value, or `OverflowError`.
fn as_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| overflow(rt, "Python int too large to convert to C long"))
}

fn check_range(rt: &mut Rt, value: i128, low: i128, high: i128, name: &str) -> PyResult<()> {
    if value < low {
        return Err(overflow(rt, &format!("{name} is less than minimum")));
    }
    if value > high {
        return Err(overflow(rt, &format!("{name} is greater than maximum")));
    }
    Ok(())
}

/// Converts a Python value to the element of `code`, with CPython's messages.
fn to_elem(rt: &mut Rt, code: Code, value: Value) -> PyResult<Elem> {
    // The common scalar assignment/append needs no Python conversion. Rejecting an
    // out-of-range value here would lose the per-typecode OverflowError messages below.
    if value.is_int_or_bool() {
        let n = value.as_int();
        let shift = 64 - code.size.min(8) * 8;
        match code.kind {
            Kind::Signed if (n << shift) >> shift == n => return Ok(Elem::Int(i128::from(n))),
            Kind::Unsigned if n >= 0 && (n as u64) <= u64::MAX >> shift => {
                return Ok(Elem::Int(i128::from(n)));
            }
            Kind::Float => return Ok(Elem::Float(n as f64)),
            _ => {}
        }
    } else if value.is_float() && code.kind == Kind::Float {
        return Ok(Elem::Float(value.as_f64()));
    }
    let int = |value: i128| Ok(Elem::Int(value));
    match code.name.to_bytes()[0] {
        b'b' => {
            let long = i128::from(as_long(rt, value)?);
            check_range(rt, long, -32768, 32767, "signed short integer")?;
            check_range(rt, long, -128, 127, "signed char")?;
            int(long)
        }
        b'B' => {
            let long = i128::from(as_long(rt, value)?);
            check_range(rt, long, 0, 255, "unsigned byte integer")?;
            int(long)
        }
        b'h' => {
            let long = i128::from(as_long(rt, value)?);
            check_range(rt, long, -32768, 32767, "signed short integer")?;
            int(long)
        }
        b'H' => {
            let long = i128::from(as_long(rt, value)?);
            check_range(rt, long, -(1 << 31), (1 << 31) - 1, "signed integer")?;
            check_range(rt, long, 0, 65535, "unsigned short")?;
            int(long)
        }
        b'i' => {
            let long = i128::from(as_long(rt, value)?);
            check_range(rt, long, -(1 << 31), (1 << 31) - 1, "signed integer")?;
            int(long)
        }
        b'l' => int(i128::from(as_long(rt, value)?)),
        b'I' | b'L' => {
            let index = number::index(rt, value)?;
            if int::is_negative(index) {
                return Err(overflow(rt, "can't convert negative value to unsigned int"));
            }
            let Some(value) = int_i128(index).filter(|&value| value <= i128::from(u64::MAX)) else {
                return Err(overflow(
                    rt,
                    "Python int too large to convert to C unsigned long",
                ));
            };
            if code.name == c"I" && value > i128::from(u32::MAX) {
                return Err(overflow(rt, "unsigned int is greater than maximum"));
            }
            int(value)
        }
        b'q' => {
            let index = number::index(rt, value)?;
            match int_i128(index).filter(|&value| i64::try_from(value).is_ok()) {
                Some(value) => int(value),
                None => Err(overflow(rt, "int too big to convert")),
            }
        }
        b'Q' => {
            let index = number::index(rt, value)?;
            if int::is_negative(index) {
                return Err(overflow(rt, "can't convert negative int to unsigned"));
            }
            match int_i128(index).filter(|&value| value <= i128::from(u64::MAX)) {
                Some(value) => int(value),
                None => Err(overflow(rt, "int too big to convert")),
            }
        }
        b'd'..=b'f' => Ok(Elem::Float(number::as_f64(rt, value)?)),
        b'Z' => {
            let (real, imag) = objects::complex::as_c_complex(rt, value)?;
            Ok(Elem::Complex(real, imag))
        }
        _ => {
            if let Some(text) = Gc::<Str>::downcast(value) {
                let length = string::len(text);
                if length == 1 {
                    let point = string::code_points(text).next().expect("one code point");
                    return Ok(Elem::Char(point));
                }
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "array item must be a unicode character, not a string of length {length}"
                    ),
                ));
            }
            let name = rt.type_name(value);
            Err(rt.raise(
                Exc::TypeError,
                format!("array item must be a unicode character, not {name}"),
            ))
        }
    }
}

fn encode(rt: &mut Rt, code: Code, value: Value) -> PyResult<Word> {
    let elem = to_elem(rt, code, value)?;
    encode_elem(code, elem).ok_or_else(|| half_overflow(rt))
}

// ---- payload ----

struct Storage {
    data: RefCell<Vec<u8>>,
    exports: ExportCounter,
    export_shape: Cell<isize>,
}

impl Storage {
    fn buffer_span(&self) -> (*mut u8, usize) {
        let mut data = self.data.borrow_mut();
        (data.as_mut_ptr(), data.len())
    }
}

struct ArrayObject {
    code: Code,
    storage: Rc<Storage>,
}

// SAFETY: the payload owns only Rust buffers and counters; no GC references.
unsafe impl native::NativeObject for ArrayObject {
    fn external_bytes(&self) -> usize {
        self.storage.data.borrow().capacity()
    }
}

struct ArrayLease(Rc<Storage>);

// SAFETY: the lease owns only Rust storage; dropping it touches no GC object.
unsafe impl BufferLease for ArrayLease {}

impl Drop for ArrayLease {
    fn drop(&mut self) {
        self.0.exports.leave();
    }
}

fn payload(value: &Value) -> Option<&ArrayObject> {
    native::get::<ArrayObject>(value)
}

fn this_array(value: &Value) -> &ArrayObject {
    payload(value).expect("method descriptor validates the receiver")
}

fn len_of(array: &ArrayObject) -> usize {
    array.storage.data.borrow().len() / array.code.size
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("array initialized")
}

fn new_array(rt: &mut Rt, ty: Gc<Type>, code: Code, data: Vec<u8>) -> PyResult<Value> {
    let storage = Rc::new(Storage {
        data: RefCell::new(data),
        exports: ExportCounter::new(),
        export_shape: Cell::new(0),
    });
    let value = native::alloc(rt, ty, ArrayObject { code, storage })?;
    Ok(value)
}

/// A new exact `array.array` (slices, concatenation, repetition and copies never keep the
/// subclass, as in CPython).
fn exact_array(rt: &mut Rt, code: Code, data: Vec<u8>) -> PyResult<Value> {
    let ty = registered(rt, &ARRAY_TYPE);
    new_array(rt, ty, code, data)
}

/// Refuses a size change while a reachable consumer holds an export (ADR 0120: unreachable
/// views are collected first). `array` belongs to a rooted object (the receiver). When the
/// dispatch certified a direct call from a bytecode call window (`from_frame`), obsolete
/// native stack words do not keep views alive
/// ([`objects::buffer::ExportCounter::held_from_frame`]).
///
/// # Safety
/// When `from_frame` is true, the calling body holds no heap value but its rooted receiver
/// and arguments (and registered roots).
unsafe fn resize_check_from_frame(
    rt: &mut Rt,
    array: &ArrayObject,
    from_frame: bool,
) -> PyResult<()> {
    // SAFETY: caller contract.
    if unsafe { array.storage.exports.held_from_frame(rt, from_frame) } != 0 {
        return Err(rt.raise(
            Exc::BufferError,
            "cannot resize an array that is exporting buffers",
        ));
    }
    Ok(())
}

fn sync(rt: &mut Rt, this: Value) {
    native::sync_external::<ArrayObject>(rt, &this);
}

// ---- construction ----

/// The typecode named by a `str` argument, or `None` for an unknown name.
fn code_named(text: Gc<Str>) -> Option<Code> {
    if string::len(text) > 2 || !string::is_ascii(text) {
        return None;
    }
    code_of(&text.to_string())
}

fn typecode_argument(rt: &mut Rt, value: Value) -> PyResult<Code> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        let name = rt.type_name(value);
        return Err(rt.raise(
            Exc::TypeError,
            format!("array() argument 1 must be str, not {name}"),
        ));
    };
    code_named(text).ok_or_else(|| {
        rt.raise(
            Exc::ValueError,
            "bad typecode (must be b, B, u, w, h, H, i, I, l, L, q, Q, e, f, d, Zf or Zd)",
        )
    })
}

fn deprecated_u(rt: &mut Rt) -> PyResult<()> {
    let category = rt.ty(BuiltinType::DeprecationWarning).value(rt);
    super::warnings::warn(
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) },
        category,
        "The 'u' type code is deprecated and will be removed in Python 3.16",
        1,
    )
}

fn array_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    if keywords > 0 && ty == registered(rt, &ARRAY_TYPE) {
        return Err(rt.raise(Exc::TypeError, "array.array() takes no keyword arguments"));
    }
    let args = &args[..args.len() - keywords];
    match args.len() {
        0 => {
            return Err(rt.raise(
                Exc::TypeError,
                "array() takes at least 1 argument (0 given)",
            ));
        }
        1 | 2 => {}
        count => {
            return Err(rt.raise(
                Exc::TypeError,
                format!("array() takes at most 2 arguments ({count} given)"),
            ));
        }
    }
    let code = typecode_argument(rt, args[0])?;
    let initializer = args.get(1).copied();
    if let Some(init) = initializer {
        if Gc::<Str>::downcast(init).is_some() && !code.is_char() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "cannot use a str to initialize an array with typecode '{}'",
                    code.name()
                ),
            ));
        }
        if let Some(source) = payload(&init)
            && source.code.is_char()
            && !code.is_char()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "cannot use a unicode array to initialize an array with typecode '{}'",
                    code.name()
                ),
            ));
        }
    }
    if code.name == c"u" {
        deprecated_u(rt)?;
    }
    rooted(rt, 1, |rt, slots| {
        slots.set(0, new_array(rt, ty, code, Vec::new())?);
        let this = slots[0];
        if let Some(init) = initializer {
            if let Some(text) = Gc::<Str>::downcast(init) {
                let points: Vec<u32> = string::code_points(text).collect();
                append_points(this_array(&this), &points);
            } else if bytes::len(init).is_some()
                || rt.is_exact(init, BuiltinType::ByteArray)
                || rt.has_type_flags(init, TypeFlags::BYTEARRAY_SUBCLASS)
            {
                let data = buffer::to_vec(rt, init)?;
                frombytes_data(rt, this, &data, false)?;
            } else if let Some(source) = payload(&init)
                && source.code.same(code)
            {
                let data = source.storage.data.borrow().clone();
                this_array(&this)
                    .storage
                    .data
                    .borrow_mut()
                    .extend_from_slice(&data);
            } else {
                extend_iterable(rt, this, init, false)?;
            }
        }
        sync(rt, this);
        Ok(this)
    })
}

fn append_points(array: &ArrayObject, points: &[u32]) {
    let mut data = array.storage.data.borrow_mut();
    for &point in points {
        data.extend_from_slice(&point.to_ne_bytes());
    }
}

/// Appends every item of `iterable`, converting each; nothing is appended on error after
/// the failing item (CPython appends item by item, so earlier items stay). `from_frame` as
/// for [`insert_value`].
fn extend_iterable(rt: &mut Rt, this: Value, iterable: Value, from_frame: bool) -> PyResult<()> {
    rooted(rt, 2, |rt, slots| {
        slots.set(0, container::iter(rt, iterable)?);
        while let Some(item) = container::next(rt, slots[0])? {
            slots.set(1, item);
            // The iterator and the item are registered roots.
            insert_value(rt, this, isize::MAX, slots[1], from_frame)?;
        }
        Ok(())
    })
}

/// `ins1`: converts `value`, grows the array at `position` (clamped like `list.insert`),
/// then stores the item. A float too large for `e` passes the conversion and fails the
/// store, so, as in CPython, the new slot stays with the bytes the move left in it (zeros
/// at the end, a copy of the shifted neighbour elsewhere) and `OverflowError` is raised.
/// `from_frame` certifies that the caller holds no heap value but the receiver and rooted
/// values ([`resize_check_from_frame`]).
fn insert_value(
    rt: &mut Rt,
    this: Value,
    position: isize,
    value: Value,
    from_frame: bool,
) -> PyResult<()> {
    let code = this_array(&this).code;
    let elem = to_elem(rt, code, value)?;
    let word = encode_elem(code, elem);
    let array = this_array(&this);
    // SAFETY: past the conversion this body holds Rust data only; the certificate is the
    // caller's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    let length = len_of(array) as isize;
    let position = if position < 0 {
        (position + length).max(0)
    } else {
        position.min(length)
    } as usize;
    let at = position * code.size;
    {
        let mut data = array.storage.data.borrow_mut();
        let item = match word {
            Some(word) => word[..code.size].to_vec(),
            None if at < data.len() => data[at..at + code.size].to_vec(),
            None => vec![0; code.size],
        };
        data.splice(at..at, item);
    }
    sync(rt, this);
    if word.is_none() {
        return Err(half_overflow(rt));
    }
    Ok(())
}

/// Appends the machine values `data` (a Rust buffer); `from_frame` certifies that the caller
/// holds no heap value but the receiver and its arguments ([`resize_check_from_frame`]).
fn frombytes_data(rt: &mut Rt, this: Value, data: &[u8], from_frame: bool) -> PyResult<()> {
    let array = this_array(&this);
    if !data.len().is_multiple_of(array.code.size) {
        return Err(rt.raise(Exc::ValueError, "bytes length not a multiple of item size"));
    }
    if data.is_empty() {
        return Ok(());
    }
    // SAFETY: `data` is Rust-owned; the certificate is the caller's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    array.storage.data.borrow_mut().extend_from_slice(data);
    sync(rt, this);
    Ok(())
}

// ---- sequence protocol ----

fn len(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(len_of(this_array(&this)) as i64).expect("length fits"))
}

fn trace_len(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    (names.is_none() && args.is_empty()).then(|| len(rt, this))
}

fn elem_at(array: &ArrayObject, index: usize) -> Elem {
    read(array.code, &array.storage.data.borrow(), index)
}

#[inline]
fn normalize(rt: &mut Rt, key: Value, array: &ArrayObject, message: &str) -> PyResult<usize> {
    let index = if key.is_int_or_bool() && let Ok(index) = isize::try_from(key.as_int()) {
        index
    } else {
        cold_path();
        number::index_isize(rt, key, Some(Exc::IndexError))?
    };
    // __index__ can resize the array. Never normalize against the pre-conversion length.
    let length = len_of(array);
    let index = if index < 0 {
        index + length as isize
    } else {
        index
    };
    if index < 0 || index as usize >= length {
        return Err(rt.raise(Exc::IndexError, message.to_owned()));
    }
    Ok(index as usize)
}

fn has_index(rt: &Rt, key: Value) -> bool {
    key.is_int_or_bool() || key.is_bigint() || rt.type_of(key).slot(objects::Slot::Index).is_some()
}

/// `(start, step, count)` of a slice over `length` items.
fn slice_span(rt: &mut Rt, key: Gc<Slice>, length: usize) -> PyResult<(isize, isize, usize)> {
    let length_value = Value::int(length as i64).expect("length fits");
    let (start, stop, step) = slice::indices(rt, key, length_value)?;
    let count = if step > 0 {
        if stop > start {
            ((stop - start - 1) / step + 1) as usize
        } else {
            0
        }
    } else if stop < start {
        ((start - stop - 1) / -step + 1) as usize
    } else {
        0
    };
    Ok((start, step, count))
}

/// Normalize an immediate subscript against the live number of 64-bit words.
#[inline]
fn word_index(key: Value, length: usize) -> Option<usize> {
    let index = key.as_int();
    usize::try_from(if index < 0 { index + length as i64 } else { index }).ok()
}

fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let array = this_array(&this);
    if key.is_int_or_bool() && array.code.is_i64() {
        let value = {
            let data = array.storage.data.borrow();
            let (words, _) = data.as_chunks::<8>();
            word_index(key, words.len()).and_then(|i| words.get(i)).copied()
        };
        let word = value.ok_or_else(|| rt.raise(Exc::IndexError, "array index out of range"))?;
        return int::from_i64(rt, i64::from_ne_bytes(word));
    }
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let (start, step, count) = slice_span(rt, key, len_of(array))?;
        let size = array.code.size;
        let data = array.storage.data.borrow();
        let mut out = Vec::with_capacity(count * size);
        for position in 0..count {
            let index = (start + position as isize * step) as usize;
            out.extend_from_slice(&data[index * size..][..size]);
        }
        drop(data);
        let code = array.code;
        return exact_array(rt, code, out);
    }
    if !has_index(rt, key) {
        return Err(rt.raise(Exc::TypeError, "array indices must be integers"));
    }
    let index = normalize(rt, key, array, "array index out of range")?;
    let elem = elem_at(array, index);
    elem_value(rt, elem)
}

/// `a[key] = value`; `from_frame` certifies a direct call from a bytecode call window or
/// slow path, as for [`insert_value`].
fn setitem(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let [key, value] = [args[0], args[1]];
    let array = this_array(&this);
    let code = array.code;
    if key.is_int_or_bool() && code.is_i64()
        && (value.is_int_or_bool() || value.is_bigint())
        && let Some(value) = int::to_i64(value)
    {
        let mut data = array.storage.data.borrow_mut();
        let (words, _) = data.as_chunks_mut::<8>();
        if let Some(word) = word_index(key, words.len()).and_then(|i| words.get_mut(i)) {
            *word = value.to_ne_bytes();
            return Ok(Value::NONE);
        }
        drop(data);
        return Err(rt.raise(Exc::IndexError, "array assignment index out of range"));
    }
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let Some(source) = payload(&value) else {
            let name = rt.type_name(value);
            return Err(rt.raise(
                Exc::TypeError,
                format!("can only assign array (not \"{name}\") to array slice"),
            ));
        };
        if !source.code.same(code) {
            return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
        }
        let replacement = source.storage.data.borrow().clone();
        assign_slice(rt, this, key, &replacement, from_frame)?;
        return Ok(Value::NONE);
    }
    if !has_index(rt, key) {
        return Err(rt.raise(Exc::TypeError, "array indices must be integers"));
    }
    let index = normalize(
        rt,
        key,
        this_array(&this),
        "array assignment index out of range",
    )?;
    let word = encode(rt, code, value)?;
    let array = this_array(&this);
    let mut data = array.storage.data.borrow_mut();
    // Converting the value may have run Python that shrank the array (CPython re-checks
    // the index too).
    if index * code.size >= data.len() {
        drop(data);
        return Err(rt.raise(Exc::IndexError, "array assignment index out of range"));
    }
    data[index * code.size..][..code.size].copy_from_slice(&word[..code.size]);
    Ok(Value::NONE)
}

// Scalar format conversion can run Python for an arbitrary object. Restrict trace bodies
// to exact primitives; indexing never exports the Vec or retains its address.
fn trace_getitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key] = args else { return None };
    (names.is_none() && key.is_int()).then(|| getitem(rt, this, key))
}

fn trace_setitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key, value] = args else { return None };
    (names.is_none() && key.is_int() && (value.is_int_or_bool() || value.is_bigint() || value.is_float()))
        .then(|| setitem(rt, this, args, false))
}

/// Assigns the machine values `replacement` (a Rust buffer) to the slice `key`; `from_frame`
/// as for [`insert_value`].
fn assign_slice(
    rt: &mut Rt,
    this: Value,
    key: Gc<Slice>,
    replacement: &[u8],
    from_frame: bool,
) -> PyResult<()> {
    let array = this_array(&this);
    let size = array.code.size;
    let length = len_of(array);
    let (start, step, count) = slice_span(rt, key, length)?;
    let needed = replacement.len() / size;
    if step == 1 {
        if needed != count {
            // SAFETY: past the slice's conversion this body holds Rust data only; the
            // certificate is the caller's.
            unsafe { resize_check_from_frame(rt, array, from_frame) }?;
        }
        let start = start as usize * size;
        array
            .storage
            .data
            .borrow_mut()
            .splice(start..start + count * size, replacement.iter().copied());
        sync(rt, this);
        return Ok(());
    }
    if needed == 0 && count > 0 {
        return delete_positions(rt, this, start, step, count, from_frame);
    }
    if needed != count {
        return Err(rt.raise(
            Exc::ValueError,
            format!("attempt to assign array of size {needed} to extended slice of size {count}"),
        ));
    }
    let mut data = array.storage.data.borrow_mut();
    for position in 0..count {
        let index = (start + position as isize * step) as usize;
        data[index * size..][..size].copy_from_slice(&replacement[position * size..][..size]);
    }
    Ok(())
}

/// Deletes `count` items from `start` by `step`; `from_frame` as for [`insert_value`].
fn delete_positions(
    rt: &mut Rt,
    this: Value,
    start: isize,
    step: isize,
    count: usize,
    from_frame: bool,
) -> PyResult<()> {
    let array = this_array(&this);
    if count == 0 {
        return Ok(());
    }
    // SAFETY: the caller holds Rust data only besides its receiver and arguments; the
    // certificate is the caller's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    let size = array.code.size;
    // The positions in ascending order: `first`, `first + stride`, … (`count` of them).
    let (first, stride) = if step < 0 {
        ((start + step * (count as isize - 1)) as usize, step.unsigned_abs())
    } else {
        (start as usize, step as usize)
    };
    {
        let mut data = array.storage.data.borrow_mut();
        let old = data.len() / size;
        if stride == 1 {
            data.drain(first * size..(first + count) * size);
        } else {
            // Compacts in place: every kept item moves down over the deleted ones before it.
            let length = data.len() / size;
            let mut write = first;
            let mut deleted = 0;
            for read in first..length {
                if deleted < count && read == first + deleted * stride {
                    deleted += 1;
                } else {
                    data.copy_within(read * size..(read + 1) * size, write * size);
                    write += 1;
                }
            }
            data.truncate(write * size);
        }
        // CPython's `array_resize`: a shrink by fewer than 16 items keeps the allocation,
        // a larger one reallocates with its growth headroom.
        let new = data.len() / size;
        if old >= new + 16 {
            data.shrink_to((new + (new >> 4) + if new < 8 { 3 } else { 7 }) * size);
        }
    }
    sync(rt, this);
    Ok(())
}

/// `del a[key]`; `from_frame` as for [`setitem`].
fn delitem(rt: &mut Rt, this: Value, key: Value, from_frame: bool) -> PyResult<Value> {
    let array = this_array(&this);
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let (start, step, count) = slice_span(rt, key, len_of(array))?;
        delete_positions(rt, this, start, step, count, from_frame)?;
        return Ok(Value::NONE);
    }
    if !has_index(rt, key) {
        return Err(rt.raise(Exc::TypeError, "array indices must be integers"));
    }
    let index = normalize(rt, key, array, "array assignment index out of range")?;
    delete_positions(rt, this, index as isize, 1, 1, from_frame)?;
    Ok(Value::NONE)
}

/// Index of the first element equal (`==`) to `value` in `start .. stop`.
fn find(
    rt: &mut Rt,
    this: Value,
    value: Value,
    start: usize,
    stop: usize,
) -> PyResult<Option<usize>> {
    rooted(rt, 1, |rt, slots| {
        let mut index = start;
        while index < stop.min(len_of(this_array(&this))) {
            let elem = elem_at(this_array(&this), index);
            slots.set(0, elem_value(rt, elem)?);
            if compare::eq(rt, slots[0], value)? {
                return Ok(Some(index));
            }
            index += 1;
        }
        Ok(None)
    })
}

fn contains(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        find(rt, this, value, 0, usize::MAX)?.is_some(),
    ))
}

fn count(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let mut total = 0;
    let mut start = 0;
    while let Some(index) = find(rt, this, value, start, usize::MAX)? {
        total += 1;
        start = index + 1;
    }
    int::from_i64(rt, total)
}

fn index_bound(rt: &mut Rt, value: Option<&Value>, default: isize) -> PyResult<isize> {
    let Some(&value) = value else { return Ok(default) };
    if value.is_int_or_bool() && let Ok(bound) = isize::try_from(value.as_int()) {
        return Ok(bound);
    }
    if !has_index(rt, value) {
        return Err(rt.raise(
            Exc::TypeError,
            "slice indices must be integers or have an __index__ method",
        ));
    }
    number::index_isize(rt, value, None)
}

fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(&needle) = args.first() else {
        return Err(rt.raise(Exc::TypeError, "index expected at least 1 argument, got 0"));
    };
    // Both __index__ conversions precede the first length read. A comparison can
    // subsequently grow the array; positive bounds must not truncate that search.
    let start = index_bound(rt, args.get(1), 0)?;
    let stop = index_bound(rt, args.get(2), isize::MAX)?;
    let array = this_array(&this);
    let len = len_of(array) as isize;
    let normalize = |i: isize| (if i < 0 { (len + i).max(0) } else { i }) as usize;
    let (start, stop) = (normalize(start), normalize(stop));
    let found = if array.code.name == c"i" && needle.is_int_or_bool() {
        i32::try_from(needle.as_int()).ok().and_then(|needle| {
            let data = array.storage.data.borrow();
            let (words, _) = data.as_chunks::<4>();
            let window = words.get(start..stop.min(words.len()))?;
            buffer::position(window, buffer::Probe::exact(u64::from(needle.cast_unsigned()))).map(|i| start + i)
        })
    } else {
        find(rt, this, needle, start, stop)?
    };
    match found {
        Some(found) => int::from_i64(rt, found as i64),
        None => Err(rt.raise(Exc::ValueError, "array.index(x): x not in array")),
    }
}

fn remove(rt: &mut Rt, this: Value, value: Value, from_frame: bool) -> PyResult<Value> {
    match find(rt, this, value, 0, usize::MAX)? {
        Some(found) => {
            // Past the search this body holds only its receiver and argument.
            delete_positions(rt, this, found as isize, 1, 1, from_frame)?;
            Ok(Value::NONE)
        }
        None => Err(rt.raise(Exc::ValueError, "array.remove(x): x not in array")),
    }
}

fn append(rt: &mut Rt, this: Value, value: Value, from_frame: bool) -> PyResult<Value> {
    insert_value(rt, this, isize::MAX, value, from_frame)?;
    Ok(Value::NONE)
}

fn insert(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let position = number::index_isize(rt, args[0], None)?;
    insert_value(rt, this, position, args[1], from_frame)?;
    Ok(Value::NONE)
}

fn pop(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let requested = match args.first() {
        Some(&value) => number::index_isize(rt, value, None)?,
        None => -1,
    };
    let array = this_array(&this);
    let length = len_of(array);
    if length == 0 {
        return Err(rt.raise(Exc::IndexError, "pop from empty array"));
    }
    let position = if requested < 0 {
        requested + length as isize
    } else {
        requested
    };
    if position < 0 || position as usize >= length {
        return Err(rt.raise(Exc::IndexError, "pop index out of range"));
    }
    let elem = elem_at(array, position as usize);
    // SAFETY: past the conversion this body holds Rust data only; the certificate is the
    // dispatch's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    let value = elem_value(rt, elem)?;
    rooted(rt, 1, |rt, slots| {
        slots.set(0, value);
        delete_positions(rt, this, position, 1, 1, false)?;
        Ok(slots[0])
    })
}

fn extend_method(rt: &mut Rt, this: Value, iterable: Value, from_frame: bool) -> PyResult<Value> {
    if let Some(source) = payload(&iterable) {
        if !source.code.same(this_array(&this).code) {
            return Err(rt.raise(Exc::TypeError, "can only extend with array of same kind"));
        }
        let data = source.storage.data.borrow().clone();
        frombytes_data(rt, this, &data, from_frame)?;
        return Ok(Value::NONE);
    }
    extend_iterable(rt, this, iterable, from_frame)?;
    Ok(Value::NONE)
}

fn concat(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(source) = payload(&other) else {
        let name = rt.type_name(other);
        return Err(rt.raise(
            Exc::TypeError,
            format!("can only append array (not \"{name}\") to array"),
        ));
    };
    let array = this_array(&this);
    if !source.code.same(array.code) {
        return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
    }
    let mut data = array.storage.data.borrow().clone();
    data.extend_from_slice(&source.storage.data.borrow());
    let code = array.code;
    exact_array(rt, code, data)
}

/// `a += other`; `from_frame` as for [`setitem`].
fn inplace_concat(rt: &mut Rt, this: Value, other: Value, from_frame: bool) -> PyResult<Value> {
    let Some(source) = payload(&other) else {
        let name = rt.type_name(other);
        return Err(rt.raise(
            Exc::TypeError,
            format!("can only extend array with array (not \"{name}\")"),
        ));
    };
    if !source.code.same(this_array(&this).code) {
        return Err(rt.raise(Exc::TypeError, "can only extend with array of same kind"));
    }
    let data = source.storage.data.borrow().clone();
    frombytes_data(rt, this, &data, from_frame)?;
    Ok(this)
}

fn repeat_count(rt: &mut Rt, count: Value) -> PyResult<usize> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    Ok(count.max(0) as usize)
}

/// Reserve the complete result before writing. Unlike `slice::repeat`, allocation failure
/// must raise Python's `MemoryError`, not abort or leave a partially repeated array.
fn reserve_repeat(out: &mut Vec<u8>, seed_len: usize, times: usize) -> Option<usize> {
    let total = seed_len.checked_mul(times)?;
    out.try_reserve_exact(total.saturating_sub(out.len())).ok()?;
    Some(total)
}

fn fill_repeat(out: &mut Vec<u8>, total: usize, item_size: usize) {
    if out.len() == total {
        return;
    }
    if out.len() == item_size && out[1..].iter().all(|&b| b == out[0]) {
        out.resize(total, out[0]);
        return;
    }
    while out.len() < total {
        let copy = out.len().min(total - out.len());
        out.extend_from_within(..copy);
    }
}

fn repeat(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    if !has_index(rt, count) {
        if !count.is_float() {
            number::index(rt, count)?;
        }
        let name = rt.type_name(count);
        return Err(rt.raise(
            Exc::TypeError,
            format!("can't multiply sequence by non-int of type '{name}'"),
        ));
    }
    let times = repeat_count(rt, count)?;
    let array = this_array(&this);
    let seed = array.storage.data.borrow();
    let mut out = Vec::new();
    let Some(total) = reserve_repeat(&mut out, seed.len(), times) else {
        drop(seed);
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    if total != 0 {
        out.extend_from_slice(&seed);
        fill_repeat(&mut out, total, array.code.size);
    }
    drop(seed);
    exact_array(rt, array.code, out)
}

/// `a *= count`; `from_frame` as for [`setitem`].
fn inplace_repeat(rt: &mut Rt, this: Value, count: Value, from_frame: bool) -> PyResult<Value> {
    let times = repeat_count(rt, count)?;
    let array = this_array(&this);
    if times == 1 || array.storage.data.borrow().is_empty() {
        return Ok(this);
    }
    // SAFETY: past the conversion this body holds only its receiver; the certificate is the
    // dispatch's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    let mut data = array.storage.data.borrow_mut();
    if times == 0 {
        *data = Vec::new();
    } else {
        let len = data.len();
        let Some(total) = reserve_repeat(&mut data, len, times) else {
            drop(data);
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        };
        fill_repeat(&mut data, total, array.code.size);
    }
    drop(data);
    sync(rt, this);
    Ok(this)
}

// ---- comparisons ----

fn elem_cmp(a: Elem, b: Elem) -> Option<Ordering> {
    match (a, b) {
        (Elem::Int(x), Elem::Int(y)) => Some(x.cmp(&y)),
        (Elem::Float(x), Elem::Float(y)) => x.partial_cmp(&y),
        (Elem::Char(x), Elem::Char(y)) => Some(x.cmp(&y)),
        (Elem::Int(x), Elem::Float(y)) => int_float_cmp(x, y),
        (Elem::Float(x), Elem::Int(y)) => int_float_cmp(y, x).map(Ordering::reverse),
        _ => None,
    }
}

/// Exact comparison of an integer with a float (`None` for NaN).
fn int_float_cmp(integer: i128, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    if float >= 2f64.powi(127) {
        return Some(Ordering::Less);
    }
    if float < -(2f64.powi(127)) {
        return Some(Ordering::Greater);
    }
    let floor = float.floor();
    match integer.cmp(&(floor as i128)) {
        Ordering::Equal if float > floor => Some(Ordering::Less),
        other => Some(other),
    }
}

fn op_holds(op: RichOp, ordering: Option<Ordering>) -> bool {
    match (op, ordering) {
        (RichOp::Ne, None) => true,
        (_, None) => false,
        (RichOp::Lt, Some(order)) => order == Ordering::Less,
        (RichOp::Le, Some(order)) => order != Ordering::Greater,
        (RichOp::Eq, Some(order)) => order == Ordering::Equal,
        (RichOp::Ne, Some(order)) => order != Ordering::Equal,
        (RichOp::Gt, Some(order)) => order == Ordering::Greater,
        (RichOp::Ge, Some(order)) => order != Ordering::Less,
    }
}

fn richcompare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let Some(right) = payload(&other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let left = this_array(&this);
    let (left_len, right_len) = (len_of(left), len_of(right));
    if left_len != right_len && matches!(op, RichOp::Eq | RichOp::Ne) {
        return Ok(Value::from_bool(op == RichOp::Ne));
    }
    if left.code.kind == Kind::Complex || right.code.kind == Kind::Complex {
        return compare_objects(rt, this, other, op);
    }
    let mixed = left.code.is_char() != right.code.is_char();
    for index in 0..left_len.min(right_len) {
        let (a, b) = (elem_at(left, index), elem_at(right, index));
        if mixed {
            return rooted(rt, 2, |rt, slots| {
                slots.set(0, elem_value(rt, a)?);
                slots.set(1, elem_value(rt, b)?);
                if matches!(op, RichOp::Eq | RichOp::Ne) {
                    return Ok(Value::from_bool(op == RichOp::Ne));
                }
                compare::rich_compare(rt, slots[0], slots[1], op)
            });
        }
        let ordering = elem_cmp(a, b);
        if ordering != Some(Ordering::Equal) {
            return Ok(Value::from_bool(match op {
                RichOp::Eq => false,
                RichOp::Ne => true,
                _ => op_holds(op, ordering),
            }));
        }
    }
    Ok(Value::from_bool(op_holds(
        op,
        Some(left_len.cmp(&right_len)),
    )))
}

/// `array_richcompare` over item objects: the first pair that is not `==` decides, through
/// the operator itself for orderings (complex items raise `TypeError` there).
fn compare_objects(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    rooted(rt, 2, |rt, slots| {
        let mut index = 0;
        loop {
            let (left, right) = (this_array(&this), payload(&other).expect("array operand"));
            if index >= len_of(left) || index >= len_of(right) {
                let ordering = len_of(left).cmp(&len_of(right));
                return Ok(Value::from_bool(op_holds(op, Some(ordering))));
            }
            let (a, b) = (elem_at(left, index), elem_at(right, index));
            slots.set(0, elem_value(rt, a)?);
            slots.set(1, elem_value(rt, b)?);
            if !compare::eq(rt, slots[0], slots[1])? {
                return match op {
                    RichOp::Eq => Ok(Value::FALSE),
                    RichOp::Ne => Ok(Value::TRUE),
                    _ => compare::rich_compare(rt, slots[0], slots[1], op),
                };
            }
            index += 1;
        }
    })
}

fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Eq)
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Ne)
}
fn lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Lt)
}
fn le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Le)
}
fn gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Gt)
}
fn ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    richcompare(rt, this, other, RichOp::Ge)
}

// ---- conversions ----

fn tolist(rt: &mut Rt, this: Value) -> PyResult<Value> {
    rooted(rt, 2, |rt, slots| {
        slots.set(0, list::from_slice(rt, &[])?);
        let target = Gc::<list::List>::exact(slots[0]).expect("new list");
        let mut index = 0;
        while index < len_of(this_array(&this)) {
            let elem = elem_at(this_array(&this), index);
            slots.set(1, elem_value(rt, elem)?);
            list::append(rt, target, slots[1])?;
            index += 1;
        }
        Ok(slots[0])
    })
}

fn tobytes(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = this_array(&this).storage.data.borrow().clone();
    bytes::from_bytes(rt, &data)
}

fn frombytes(rt: &mut Rt, this: Value, data: Value, from_frame: bool) -> PyResult<Value> {
    let data = buffer::to_vec(rt, data)?;
    frombytes_data(rt, this, &data, from_frame)?;
    Ok(Value::NONE)
}

fn fromlist(rt: &mut Rt, this: Value, items: Value, from_frame: bool) -> PyResult<Value> {
    let Some(items) = Gc::<list::List>::downcast(items) else {
        return Err(rt.raise(Exc::TypeError, "arg must be list"));
    };
    let code = this_array(&this).code;
    let mut words = Vec::with_capacity(list::len(items) * code.size);
    let mut index = 0;
    while let Some(item) = list::item_at(items, index) {
        let word = encode(rt, code, item)?;
        words.extend_from_slice(&word[..code.size]);
        index += 1;
    }
    frombytes_data(rt, this, &words, from_frame)?;
    Ok(Value::NONE)
}

fn tounicode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(&this);
    if !array.code.is_char() {
        return Err(rt.raise(
            Exc::ValueError,
            "tounicode() may only be called on unicode type arrays ('u' or 'w')",
        ));
    }
    let points: Vec<u32> = (0..len_of(array))
        .map(|index| match elem_at(array, index) {
            Elem::Char(point) => point,
            _ => unreachable!("character array"),
        })
        .collect();
    if let Some(&bad) = points.iter().find(|&&point| point > 0x10_ffff) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("character U+{bad:x} is not in range [U+0000; U+10ffff]"),
        ));
    }
    string::from_code_points(rt, &points)
}

fn fromunicode(rt: &mut Rt, this: Value, text: Value, from_frame: bool) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(text) else {
        let name = rt.type_name(text);
        return Err(rt.raise(
            Exc::TypeError,
            format!("fromunicode() argument must be str, not {name}"),
        ));
    };
    let array = this_array(&this);
    if !array.code.is_char() {
        return Err(rt.raise(
            Exc::ValueError,
            "fromunicode() may only be called on unicode type arrays ('u' or 'w')",
        ));
    }
    let points: Vec<u32> = string::code_points(text).collect();
    if !points.is_empty() {
        // SAFETY: the code points are Rust data and `text` is the rooted argument; the
        // certificate is the dispatch's.
        unsafe { resize_check_from_frame(rt, array, from_frame) }?;
        append_points(array, &points);
        sync(rt, this);
    }
    Ok(Value::NONE)
}

fn fromfile(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let [file, count] = [args[0], args[1]];
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    if count < 0 {
        return Err(rt.raise(Exc::ValueError, "negative count"));
    }
    let size = this_array(&this).code.size;
    let Some(wanted) = (count as usize).checked_mul(size) else {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    let data = rooted(rt, 1, |rt, slots| {
        let read = intern::intern_static(rt, "read")?;
        slots.set(0, attribute::getattr(rt, file, read)?);
        let wanted_value = int::from_i64(rt, wanted as i64)?;
        let result = call::call(rt, slots[0], &[wanted_value], Value::NONE)?;
        match bytes::as_vec(result) {
            Some(data) if rt.has_type_flags(result, TypeFlags::BYTES_SUBCLASS) => Ok(data),
            _ => Err(rt.raise(Exc::TypeError, "read() didn't return bytes")),
        }
    })?;
    frombytes_data(rt, this, &data, false)?;
    if data.len() != wanted {
        return Err(rt.raise(Exc::EOFError, "read() didn't return enough bytes"));
    }
    Ok(Value::NONE)
}

fn tofile(rt: &mut Rt, this: Value, file: Value) -> PyResult<Value> {
    const BLOCK: usize = 64 * 1024;
    let data = this_array(&this).storage.data.borrow().clone();
    rooted(rt, 2, |rt, slots| {
        let write = intern::intern_static(rt, "write")?;
        slots.set(0, attribute::getattr(rt, file, write)?);
        for chunk in data.chunks(BLOCK) {
            slots.set(1, bytes::from_bytes(rt, chunk)?);
            call::call(rt, slots[0], &[slots[1]], Value::NONE)?;
        }
        Ok(())
    })?;
    Ok(Value::NONE)
}

fn byteswap(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(&this);
    // Complex items swap each component.
    let size = if array.code.kind == Kind::Complex {
        array.code.size / 2
    } else {
        array.code.size
    };
    if !matches!(size, 1 | 2 | 4 | 8) {
        return Err(rt.raise(
            Exc::RuntimeError,
            "don't know how to byteswap this array type",
        ));
    }
    for chunk in array.storage.data.borrow_mut().chunks_mut(size) {
        chunk.reverse();
    }
    Ok(Value::NONE)
}

fn reverse(_: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(&this);
    let size = array.code.size;
    let mut data = array.storage.data.borrow_mut();
    let count = data.len() / size;
    for index in 0..count / 2 {
        let other = count - 1 - index;
        for byte in 0..size {
            data.swap(index * size + byte, other * size + byte);
        }
    }
    Ok(Value::NONE)
}

fn clear(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<Value> {
    let array = this_array(&this);
    if array.storage.data.borrow().is_empty() {
        return Ok(Value::NONE);
    }
    // SAFETY: this body holds only its receiver; the certificate is the dispatch's.
    unsafe { resize_check_from_frame(rt, array, from_frame) }?;
    array.storage.data.borrow_mut().clear();
    sync(rt, this);
    Ok(Value::NONE)
}

fn buffer_info(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(&this);
    let address = array.storage.data.borrow().as_ptr().addr();
    let length = len_of(array);
    rooted(rt, 2, |rt, slots| {
        slots.set(0, int::from_i128(rt, address as i128)?);
        slots.set(1, int::from_i64(rt, length as i64)?);
        tuple::from_slice(rt, slots)
    })
}

fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(&this);
    let data = array.storage.data.borrow().clone();
    let code = array.code;
    exact_array(rt, code, data)
}

fn deepcopy(rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    copy(rt, this)
}

fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let capacity = this_array(&this).storage.data.borrow().capacity();
    let base = rt.type_of(this).layout().basic_size as usize + size_of::<ArrayObject>();
    int::from_i64(rt, (base + capacity) as i64)
}

fn typecode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    string::from_str(rt, this_array(&this).code.name())
}

fn itemsize(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(this_array(&this).code.size as i64).expect("small"))
}

fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.type_of(this);
    // CPython's `_PyType_Name`: the part of `tp_name` after the last dot (`array`, `S`).
    let qualified =
        Gc::<Str>::downcast(ty.name.get()).map_or_else(String::new, |name| name.to_string());
    let name = qualified.rsplit('.').next().unwrap_or_default().to_owned();
    let array = this_array(&this);
    let letter = array.code.name();
    if len_of(array) == 0 {
        return string::from_str(rt, &format!("{name}('{letter}')"));
    }
    let contents = if array.code.is_char() {
        tounicode(rt, this)?
    } else {
        tolist(rt, this)?
    };
    let text = rooted(rt, 1, |rt, slots| {
        slots.set(0, contents);
        repr::repr(rt, slots[0])
    })?;
    let text = Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string());
    string::from_str(rt, &format!("{name}('{letter}', {text})"))
}

fn reduce_ex(rt: &mut Rt, this: Value, protocol: Value) -> PyResult<Value> {
    let protocol = number::index_isize(rt, protocol, None)?;
    rooted(rt, 4, |rt, slots| {
        let key = intern::intern_static(rt, "__dict__")?;
        slots.set(
            0,
            attribute::getattr_opt(rt, this, key)?.unwrap_or(Value::NONE),
        );
        let class = rt.type_of(this).value(rt);
        let array = this_array(&this);
        let code = array.code;
        if protocol < 3 {
            slots.set(1, typecode(rt, this)?);
            slots.set(2, tolist(rt, this)?);
            slots.set(3, tuple::from_slice(rt, &[slots[1], slots[2]])?);
            return tuple::from_slice(rt, &[class, slots[3], slots[0]]);
        }
        slots.set(1, typecode(rt, this)?);
        let data = array.storage.data.borrow().clone();
        slots.set(2, bytes::from_bytes(rt, &data)?);
        let mformat = Value::int(code.mformat()).expect("small");
        slots.set(
            3,
            tuple::from_slice(rt, &[class, slots[1], mformat, slots[2]])?,
        );
        let reconstructor = reconstructor_function(rt)?;
        tuple::from_slice(rt, &[reconstructor, slots[3], slots[0]])
    })
}

fn reconstructor_function(rt: &mut Rt) -> PyResult<Value> {
    let module = rt.import_module("array")?;
    let key = intern::intern_static(rt, "_array_reconstructor")?;
    attribute::getattr(rt, module, key)
}

fn class_getitem(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

// ---- iterator ----

struct ArrayIterator {
    array: Value,
    index: Cell<usize>,
    done: Cell<bool>,
}

// SAFETY: `array` is reported to the tracer and never changes after allocation.
unsafe impl native::NativeObject for ArrayIterator {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.array);
    }
}

fn iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = registered(rt, &ITERATOR_TYPE);
    native::alloc(
        rt,
        ty,
        ArrayIterator {
            array: this,
            index: Cell::new(0),
            done: Cell::new(false),
        },
    )
}

fn iterator(value: &Value) -> &ArrayIterator {
    native::get::<ArrayIterator>(value).expect("method descriptor validates the receiver")
}

const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = iterator(&this);
    let array = this_array(&state.array);
    let index = state.index.get();
    if state.done.get() || index >= len_of(array) {
        state.done.set(true);
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    state.index.set(index + 1);
    let elem = elem_at(array, index);
    elem_value(rt, elem)
}

fn iterator_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = iterator(&this);
    let builtin_iter = {
        let name = intern::intern_static(rt, "iter")?;
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let builtins = unsafe { VmThread::from_rt(rt) }.builtins();
        let namespace = Gc::<objects::dict::Dict>::exact(builtins).expect("builtins dict");
        objects::dict::lookup(rt, namespace, name)?.expect("builtins.iter")
    };
    rooted(rt, 2, |rt, slots| {
        if state.done.get() {
            slots.set(0, tuple::from_slice(rt, &[])?);
            slots.set(1, tuple::from_slice(rt, &[slots[0]])?);
            return tuple::from_slice(rt, &[builtin_iter, slots[1]]);
        }
        slots.set(0, tuple::from_slice(rt, &[state.array])?);
        slots.set(1, int::from_i64(rt, state.index.get() as i64)?);
        tuple::from_slice(rt, &[builtin_iter, slots[0], slots[1]])
    })
}

fn iterator_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let index = number::index_isize(rt, state, None)?;
    let iterator = iterator(&this);
    if !iterator.done.get() {
        let length = len_of(this_array(&iterator.array)) as isize;
        iterator.index.set(index.clamp(0, length) as usize);
    }
    Ok(Value::NONE)
}

fn no_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create 'array.arrayiterator' instances",
    ))
}

// ---- _array_reconstructor ----

fn decode_mformat(rt: &mut Rt, mformat: i64, data: &[u8]) -> PyResult<(Vec<Elem>, Kind, usize)> {
    let (size, kind, big) = match mformat {
        22 | 23 => (8, Kind::Complex, mformat == 23),
        24 | 25 => (16, Kind::Complex, mformat == 25),
        26 | 27 => (2, Kind::Float, mformat == 27),
        0 => (1, Kind::Unsigned, false),
        1 => (1, Kind::Signed, false),
        2..=13 => {
            let offset = mformat - 2;
            let size = [2, 4, 8][(offset / 4) as usize];
            let signed = offset % 4 >= 2;
            (
                size,
                if signed { Kind::Signed } else { Kind::Unsigned },
                offset % 2 == 1,
            )
        }
        14 | 15 => (4, Kind::Float, mformat == 15),
        16 | 17 => (8, Kind::Float, mformat == 17),
        18 | 19 => (2, Kind::Char, mformat == 19),
        _ => (4, Kind::Char, mformat == 21),
    };
    if !data.len().is_multiple_of(size) {
        return Err(rt.raise(Exc::ValueError, "string length not a multiple of item size"));
    }
    let mut elems = Vec::with_capacity(data.len() / size);
    if kind == Kind::Char && size == 2 {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if big {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        for decoded in char::decode_utf16(units) {
            let point = decoded.map_or(0xfffd, u32::from);
            elems.push(Elem::Char(point));
        }
        return Ok((elems, kind, 4));
    }
    if kind == Kind::Complex || (kind == Kind::Float && size == 2) {
        // Every float of the item is stored in the format's byte order on its own.
        let part = if size == 2 { 2 } else { size / 2 };
        let floats: Vec<f64> = data
            .chunks(part)
            .map(|chunk| {
                let mut bytes = [0u8; 8];
                bytes[..part].copy_from_slice(chunk);
                if big {
                    bytes[..part].reverse();
                }
                match part {
                    2 => unpack_half(u16::from_le_bytes([bytes[0], bytes[1]])),
                    4 => f64::from(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                    _ => f64::from_le_bytes(bytes),
                }
            })
            .collect();
        if kind == Kind::Complex {
            elems.extend(
                floats
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[real, imag]| Elem::Complex(real, imag)),
            );
        } else {
            elems.extend(floats.into_iter().map(Elem::Float));
        }
        return Ok((elems, kind, size));
    }
    for chunk in data.chunks(size) {
        let mut word = [0u8; 8];
        if big {
            for (target, &byte) in word.iter_mut().zip(chunk.iter().rev()) {
                *target = byte;
            }
        } else {
            word[..size].copy_from_slice(chunk);
        }
        let bits = u64::from_le_bytes(word);
        elems.push(match kind {
            Kind::Unsigned => Elem::Int(i128::from(bits)),
            Kind::Signed => {
                let shift = 64 - 8 * size as u32;
                Elem::Int(i128::from(((bits << shift) as i64) >> shift))
            }
            Kind::Float if size == 4 => Elem::Float(f64::from(f32::from_bits(bits as u32))),
            Kind::Float => Elem::Float(f64::from_bits(bits)),
            Kind::Char => Elem::Char(bits as u32),
            Kind::Complex => unreachable!("complex formats are decoded above"),
        });
    }
    Ok((elems, kind, size))
}

fn array_reconstructor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [class, letter, mformat, items] = [args[0], args[1], args[2], args[3]];
    let Some(ty) = Gc::<Type>::downcast(class) else {
        let name = rt.type_name(class);
        return Err(rt.raise(
            Exc::TypeError,
            format!("first argument must be a type object, not {name}"),
        ));
    };
    let base = registered(rt, &ARRAY_TYPE);
    if !objects::mro::is_subtype(ty, base) {
        let name =
            Gc::<Str>::downcast(ty.name.get()).map_or_else(String::new, |name| name.to_string());
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} is not a subtype of array.array"),
        ));
    }
    let Some(name) = Gc::<Str>::downcast(letter) else {
        let kind = rt.type_name(letter);
        return Err(rt.raise(
            Exc::TypeError,
            format!("_array_reconstructor() argument 2 must be str, not {kind}"),
        ));
    };
    let Some(code) = code_named(name) else {
        return Err(rt.raise(Exc::ValueError, "second argument must be a valid type code"));
    };
    let mformat = number::index_isize(rt, mformat, None)? as i64;
    if !(0..=27).contains(&mformat) {
        return Err(rt.raise(
            Exc::ValueError,
            "third argument must be a valid machine format code.",
        ));
    }
    if !rt.has_type_flags(items, TypeFlags::BYTES_SUBCLASS) {
        let name = rt.type_name(items);
        return Err(rt.raise(
            Exc::TypeError,
            format!("fourth argument should be bytes, not {name}"),
        ));
    }
    let data = bytes::as_vec(items).expect("bytes");
    if mformat == code.mformat() {
        if !data.len().is_multiple_of(code.size) {
            return Err(rt.raise(Exc::ValueError, "string length not a multiple of item size"));
        }
        return new_array(rt, ty, code, data);
    }
    let (elems, kind, size) = decode_mformat(rt, mformat, &data)?;
    let target = match kind {
        Kind::Signed | Kind::Unsigned => CODES
            .iter()
            .copied()
            .find(|candidate| candidate.kind == kind && candidate.size == size)
            .expect("an integer typecode of every size"),
        _ => code,
    };
    let mut out = Vec::with_capacity(elems.len() * target.size);
    for elem in elems {
        let valid = matches!(
            (elem, target.kind),
            (Elem::Int(_), Kind::Signed | Kind::Unsigned)
                | (Elem::Float(_), Kind::Float)
                | (Elem::Char(_), Kind::Char)
                | (Elem::Complex(..), Kind::Complex)
        );
        let word = if valid {
            encode_elem(target, elem).ok_or_else(|| half_overflow(rt))?
        } else {
            let value = elem_value(rt, elem)?;
            encode(rt, target, value)?
        };
        out.extend_from_slice(&word[..target.size]);
    }
    new_array(rt, ty, target, out)
}

// ---- buffer export ----

unsafe fn export(rt: &mut Rt, this: Value, _: BufferFlags) -> PyResult<BufferExport> {
    let Some(array) = payload(&this) else {
        return Err(rt.raise(
            Exc::TypeError,
            "a bytes-like object is required, not 'array.array'",
        ));
    };
    let storage = &array.storage;
    let (pointer, length) = storage.buffer_span();
    let code = array.code;
    storage.exports.enter();
    let lease: Rc<dyn BufferLease> = Rc::new(ArrayLease(Rc::clone(storage)));
    // SAFETY: the lease owns and pins the backing vector, every resize checks the
    // counter, and the vector contains whole items of the given ASCII format.
    Ok(unsafe {
        BufferExport::contiguous_1d(
            pointer,
            length,
            core::str::from_utf8_unchecked(code.format().to_bytes()),
            code.size,
            BufferAccess::Writable,
            Some(lease),
        )
    })
}

fn counted_contiguous(this: Value, flags: BufferFlags) -> Option<CountedContiguousParts> {
    let array = payload(&this)?;
    let storage = &array.storage;
    let (buf, len) = {
        let mut data = storage.data.try_borrow_mut().ok()?;
        (data.as_mut_ptr(), data.len())
    };
    let itemsize = array.code.size;
    let shape = if flags.contains(BufferFlags::ND) {
        let count = (len / itemsize) as isize;
        // A resize cannot change `count` while any consumer can still read this field.
        // In particular, do not write it on nested acquisitions of the same extent.
        if storage.export_shape.get() != count {
            storage.export_shape.set(count);
        }
        storage.export_shape.as_ptr()
    } else {
        ptr::null_mut()
    };
    Some(CountedContiguousParts {
        buf,
        len,
        itemsize,
        // Computed either way, so the request is a select rather than a branch.
        format: flags
            .contains(BufferFlags::FORMAT)
            .then_some(array.code.format()),
        shape,
        counter: &raw const storage.exports,
    })
}

// SAFETY: the callback cannot collect or call Python; a rooted array owns the data and shape,
// and its storage cannot resize while the returned counter is raised.
static BUFFER_PROCS: BufferProcs =
    unsafe { BufferProcs::new(export).with_counted_contiguous(counted_contiguous) };

// ---- tables ----

static ARRAY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(array_new)),
    MethodDef::method("__len__", NativeFn::NoArgs(len)).with_trace(trace_len),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem))
        .as_intrinsic(objects::Intrinsic::BufferItem)
        .with_trace(trace_getitem),
    MethodDef::method(
        "__setitem__",
        NativeFn::PositionalWithFrameOrigin {
            min: 2,
            max: 2,
            f: setitem,
        },
    )
    .as_intrinsic(objects::Intrinsic::BufferItem)
    .with_trace(trace_setitem),
    MethodDef::method("__delitem__", NativeFn::OneArgWithFrameOrigin(delitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
    MethodDef::method("__add__", NativeFn::OneArg(concat)).as_sequence_slot(),
    MethodDef::method("__iadd__", NativeFn::OneArgWithFrameOrigin(inplace_concat))
        .as_sequence_slot(),
    MethodDef::method("__mul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__imul__", NativeFn::OneArgWithFrameOrigin(inplace_repeat))
        .as_sequence_slot(),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::none("__hash__"),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)).with_doc(
        "__buffer__($self, flags, /)\n--\n\nReturn a buffer object that exposes the underlying memory of the object.",
    ),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer))
        .with_doc(
            "__release_buffer__($self, buffer, /)\n--\n\nRelease the buffer object that exposes the underlying memory of the object.",
        ),
    MethodDef::method("append", NativeFn::OneArgWithFrameOrigin(append))
        .with_doc("append($self, v, /)\n--\n\nAppend new value v to the end of the array."),
    MethodDef::method("buffer_info", NativeFn::NoArgs(buffer_info)).with_doc(
        "buffer_info($self, /)\n--\n\nReturn a tuple (address, length) giving the current memory address and the length in items of the buffer used to hold array's contents.",
    ),
    MethodDef::method("byteswap", NativeFn::NoArgs(byteswap))
        .with_doc("byteswap($self, /)\n--\n\nByteswap all items of the array."),
    MethodDef::method("clear", NativeFn::NoArgsWithFrameOrigin(clear))
        .with_doc("clear($self, /)\n--\n\nRemove all items from the array."),
    MethodDef::method("__copy__", NativeFn::NoArgs(copy))
        .with_doc("__copy__($self, /)\n--\n\nReturn a copy of the array."),
    MethodDef::method("count", NativeFn::OneArg(count))
        .with_doc("count($self, v, /)\n--\n\nReturn number of occurrences of v in the array."),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(deepcopy))
        .with_doc("__deepcopy__($self, unused, /)\n--\n\nReturn a copy of the array."),
    MethodDef::method("extend", NativeFn::OneArgWithFrameOrigin(extend_method)).with_doc(
        "extend($self, bb, /)\n--\n\nAppend items to the end of the array.",
    ),
    MethodDef::method("frombytes", NativeFn::OneArgWithFrameOrigin(frombytes)).with_doc(
        "frombytes($self, buffer, /)\n--\n\nAppends items from the string, interpreting it as an array of machine values, as if it had been read from a file using the fromfile() method.",
    ),
    MethodDef::method(
        "fromfile",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: fromfile,
        },
    )
    .with_doc("fromfile($self, f, n, /)\n--\n\nRead n objects from the file object f and append them to the end of the array."),
    MethodDef::method("fromlist", NativeFn::OneArgWithFrameOrigin(fromlist))
        .with_doc("fromlist($self, list, /)\n--\n\nAppend items to array from list."),
    MethodDef::method("fromunicode", NativeFn::OneArgWithFrameOrigin(fromunicode)).with_doc(
        "fromunicode($self, ustr, /)\n--\n\nExtends this array with data from the unicode string ustr.",
    ),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 0,
            max: 3,
            f: index,
        },
    )
    .as_intrinsic(objects::Intrinsic::BufferIndex)
    .with_doc("index($self, v, start=0, stop=sys.maxsize, /)\n--\n\nReturn index of first occurrence of v in the array."),
    MethodDef::method(
        "insert",
        NativeFn::PositionalWithFrameOrigin {
            min: 2,
            max: 2,
            f: insert,
        },
    )
    .with_doc("insert($self, i, v, /)\n--\n\nInsert a new item v into the array before position i."),
    MethodDef::method(
        "pop",
        NativeFn::PositionalWithFrameOrigin {
            min: 0,
            max: 1,
            f: pop,
        },
    )
    .with_doc("pop($self, i=-1, /)\n--\n\nReturn the i-th element and delete it from the array."),
    MethodDef::method("__reduce_ex__", NativeFn::OneArg(reduce_ex))
        .with_doc("__reduce_ex__($self, value, /)\n--\n\nReturn state information for pickling."),
    MethodDef::method("remove", NativeFn::OneArgWithFrameOrigin(remove))
        .with_doc("remove($self, v, /)\n--\n\nRemove the first occurrence of v in the array."),
    MethodDef::method("reverse", NativeFn::NoArgs(reverse))
        .with_doc("reverse($self, /)\n--\n\nReverse the order of the items in the array."),
    MethodDef::method("tobytes", NativeFn::NoArgs(tobytes)).with_doc(
        "tobytes($self, /)\n--\n\nConvert the array to an array of machine values and return the bytes representation.",
    ),
    MethodDef::method("tofile", NativeFn::OneArg(tofile))
        .with_doc("tofile($self, f, /)\n--\n\nWrite all items (as machine values) to the file object f."),
    MethodDef::method("tolist", NativeFn::NoArgs(tolist)).with_doc(
        "tolist($self, /)\n--\n\nConvert array to an ordinary list with the same items.",
    ),
    MethodDef::method("tounicode", NativeFn::NoArgs(tounicode)).with_doc(
        "tounicode($self, /)\n--\n\nExtends this array with data from the unicode string ustr.",
    ),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\nSize of the array in memory, in bytes."),
    MethodDef::getter("typecode", typecode),
    MethodDef::getter("itemsize", itemsize),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)),
];

static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iterator_reduce)),
    MethodDef::method("__setstate__", NativeFn::OneArg(iterator_setstate)),
];

static MODULE_METHODS: &[MethodDef] = &[MethodDef::method(
    "_array_reconstructor",
    NativeFn::Positional {
        min: 4,
        max: 4,
        f: array_reconstructor,
    },
)];

const ARRAY_DOC: &str = "array(typecode [, initializer]) -> array\n\nReturn a new array whose items are restricted by typecode, and\ninitialized from the optional initializer value, which must be a list,\nstring or iterable over elements of the appropriate type.\n\nArrays represent basic values and behave very much like lists, except\nthe type of objects stored in them is constrained. The type is specified\nat object creation time by using a type code, which is a string.\nThe following type codes are defined:\n\n    Type code   C Type             Minimum size in bytes\n    'b'         signed integer     1\n    'B'         unsigned integer   1\n    'u'         Unicode character  2 (see note)\n    'w'         Py_UCS4            4\n    'h'         signed integer     2\n    'H'         unsigned integer   2\n    'i'         signed integer     2\n    'I'         unsigned integer   2\n    'l'         signed integer     4\n    'L'         unsigned integer   4\n    'q'         signed integer     8 (see note)\n    'Q'         unsigned integer   8 (see note)\n    'e'         16-bit IEEE floats 2\n    'f'         floating-point     4\n    'd'         floating-point     8\n    'Zf'        float complex      8\n    'Zd'        double complex     16\n\nNOTE: The 'u' typecode corresponds to Python's unicode character. On\nnarrow builds this is 2-bytes on wide builds this is 4-bytes.\n\nNOTE: The 'q' and 'Q' type codes are only available if the platform\nC compiler used to build Python supports 'long long', or, on Windows,\n'__int64'.\n\nMethods:\n\nappend() -- append a new item to the end of the array\nbuffer_info() -- return information giving the current memory info\nbyteswap() -- byteswap all the items of the array\ncount() -- return number of occurrences of an object\nextend() -- extend array by appending multiple elements from an iterable\nfromfile() -- read items from a file object\nfromlist() -- append items from the list\nfrombytes() -- append items from the string\nindex() -- return index of first occurrence of an object\ninsert() -- insert a new item into the array at a provided position\npop() -- remove and return item (default last)\nremove() -- remove first occurrence of an object\nreverse() -- reverse the order of the items in the array\ntofile() -- write all items to a file object\ntolist() -- return the array converted to an ordinary list\ntobytes() -- return the array converted to a string\n\nAttributes:\n\ntypecode -- the typecode character used to create the array\nitemsize -- the length in bytes of one array item\n";

/// Creates `array`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&ARRAY_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "array",
                module: "array",
                doc: Some(ARRAY_DOC),
                layout: native::layout(0),
                flags: TypeFlags::BASE_TYPE
                    .union(TypeFlags::SEQUENCE)
                    .union(TypeFlags::SUPPORTS_WEAKREF),
                methods: ARRAY_METHODS,
            },
            &[],
        )?;
        ty.buffer.set(Some(&BUFFER_PROCS));
        vm.register_type(&ARRAY_TYPE, ty);
        let iterator = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "arrayiterator",
                module: "array",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: ITERATOR_METHODS,
            },
            &[],
        )?;
        vm.register_type(&ITERATOR_TYPE, iterator);
    }
    let name = intern::intern_static(&mut vm.rt, "array")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "This module defines an object type which can efficiently represent\nan array of basic values: characters, integers, floating-point\nnumbers, complex numbers.  Arrays are sequence types and behave very much like lists,\nexcept that the type of objects stored in them is constrained.\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in MODULE_METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let array = vm
        .registered_type(&ARRAY_TYPE)
        .expect("registered")
        .value(&vm.rt);
    crate::module::add(vm, module, "array", array)?;
    crate::module::add(vm, module, "ArrayType", array)?;
    let mut names = [Value::NONE; CODES.len()];
    for (slot, code) in names.iter_mut().zip(CODES) {
        *slot = intern::intern_static(&mut vm.rt, code.name())?;
    }
    let typecodes = tuple::from_slice(&mut vm.rt, &names)?;
    crate::module::add(vm, module, "typecodes", typecodes)?;
    // CPython's `array_modexec`: `collections.abc.MutableSequence.register(array)`.
    let abc = intern::intern_static(&mut vm.rt, "collections.abc")?;
    let member = intern::intern_static(&mut vm.rt, "MutableSequence")?;
    let fromlist = tuple::from_slice(&mut vm.rt, &[member])?;
    let zero = Value::int(0).expect("zero");
    let abc = vm::import::import_name(vm, abc, Value::NONE, Value::NONE, fromlist, zero)?;
    let sequence = attribute::getattr(&mut vm.rt, abc, member)?;
    let register = intern::intern_static(&mut vm.rt, "register")?;
    let register = attribute::getattr(&mut vm.rt, sequence, register)?;
    call::call(&mut vm.rt, register, &[array], Value::NONE)?;
    Ok(module)
}
