//! Canonical Python integers and the `bool` subclass.

use core::cmp::Ordering;
use core::hint::{black_box, cold_path};
use core::ptr;

use abi::{GcHeader, Kind, ObjKind, Value};
use num_bigint::{BigInt as Integer, Sign};

use crate::error::{ErrArg, Exc, PyResult};
use crate::format as formatting;
use crate::layout::{Gc, HeapObject};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::typeobj::{InstanceLayout, Type, TypeFlags};

mod decimal;
pub mod fused;
mod division;
pub(crate) mod magnitude;
mod methods;
mod ntt;
mod product;
mod radix;

pub use methods::parse_new;
pub(crate) use methods::{bind, keyword_len};

/// Numeric parsers accept ASCII space and Unicode whitespace, but not ASCII separators.
pub(crate) fn numeric_space(cp: u32) -> bool {
    if cp < 128 {
        matches!(cp, 9..=13 | 32)
    } else {
        unicode::isspace(cp)
    }
}

/// Header `aux` for the arbitrary-precision representation (traces exit on it where they
/// read the inline forms).
pub const WIDE: u32 = 1;
/// Sign bit of an inline magnitude's `aux`; the other bits hold its limb count.
const NEGATIVE: u32 = 1 << 31;

/// Heap integer storage; exact immediate integers never use this family.
///
/// The header is
/// followed by two words for `i128`, an inline magnitude of up to [`INLINE_LIMBS`] limbs, or
/// an owned [`Integer`] with a separate digit allocation.
#[repr(C)]
pub struct BigInt {
    header: GcHeader,
}

/// Byte offset of an inline integer's payload: the low word of its `i128`, then the high
/// word (the JIT reads and writes these words directly).
pub const INLINE_PAYLOAD_OFFSET: usize = size_of::<BigInt>();
/// Size of an integer object holding its value inline (an `i128`).
pub const INLINE_SIZE: usize = INLINE_PAYLOAD_OFFSET + size_of::<[u64; 2]>();
const WIDE_SIZE: usize = size_of::<BigInt>() + size_of::<Integer>();
const _: () = assert!(align_of::<BigInt>() >= align_of::<Integer>());
const _: () = assert!(align_of::<BigInt>() >= align_of::<u64>());

fn digit_bytes(number: &Integer) -> usize {
    number.bits().div_ceil(64) as usize * size_of::<u64>()
}

// SAFETY: header first, zero is a valid object (inline 0), and no GC edges are held.
unsafe impl HeapObject for BigInt {
    const KIND: ObjKind = ObjKind::BigInt;
    const OWNS_EXTERNAL: bool = true;

    fn size(&self) -> usize {
        match self.header.aux() {
            0 => INLINE_SIZE,
            WIDE => WIDE_SIZE,
            aux => size_of::<Self>() + (aux & !NEGATIVE) as usize * size_of::<u64>(),
        }
    }

    unsafe fn release(&self) -> usize {
        let Some(number) = self.wide() else {
            return 0;
        };
        let bytes = digit_bytes(number);
        // SAFETY: this unreachable object's initialized tail is owned exclusively by it;
        // release runs exactly once. The collector owns the storage itself.
        unsafe { ptr::drop_in_place(self.payload().cast_mut().cast::<Integer>()) };
        bytes
    }
}

impl BigInt {
    #[inline(always)]
    const fn payload(&self) -> *const Self {
        ptr::from_ref(self).wrapping_add(1)
    }

    /// The value, when it fits `i128` (then it is always stored inline).
    #[inline(always)]
    pub fn inline(&self) -> Option<i128> {
        (self.header.aux() == 0).then(|| {
            // SAFETY: `allocate_inline` wrote two aligned words immediately after the header.
            let [low, high] = unsafe { self.payload().cast::<[u64; 2]>().read() };
            (u128::from(high) << 64 | u128::from(low)) as i128
        })
    }

    /// Digits of a known heap integer, borrowing a magnitude directly or
    /// expanding its i128 into the caller's two scratch words.
    #[inline(always)]
    pub(crate) fn limbs<'a>(&'a self, scratch: &'a mut [u64; 2]) -> Option<(bool, &'a [u64])> {
        if let Some(n) = self.inline() {
            Some(small_limbs(n, scratch))
        } else {
            self.magnitude()
        }
    }

    #[inline(always)]
    pub(crate) const fn magnitude(&self) -> Option<(bool, &[u64])> {
        let aux = self.header.aux();
        let len = (aux & !NEGATIVE) as usize;
        if len < 2 {
            return None;
        }
        // SAFETY: `allocate_limbs` initialized all `len` words before publishing this tag.
        let words = unsafe { core::slice::from_raw_parts(self.payload().cast::<u64>(), len) };
        Some((aux & NEGATIVE != 0, words))
    }

    /// Inspects an exclusively owned `BigInt` through its raw pointer (without creating a
    /// shared `&BigInt` that would alias later in-place writes), returning
    /// `(negative, len, slot_limbs)` for an inline magnitude of `>= 3` limbs.
    ///
    /// # Safety
    /// `object` must be a live, exclusively owned `BigInt`.
    #[inline(always)]
    pub(crate) unsafe fn owned_magnitude_meta(object: Gc<Self>) -> Option<(bool, usize, usize)> {
        // SAFETY: `object` is live and exclusively owned.
        let header = unsafe { &*object.header_ptr().as_ptr() };
        let aux = header.aux();
        let len = (aux & !NEGATIVE) as usize;
        if len < 3 {
            return None;
        }
        let layout = header.layout();
        if layout == u16::MAX {
            return None;
        }
        let slot_limbs =
            (gc::SizeClass::from_index(layout as usize).bytes() - size_of::<Self>()) / size_of::<u64>();
        Some((aux & NEGATIVE != 0, len, slot_limbs))
    }

    /// Mutable access to `capacity` payload words of an exclusively owned `BigInt` via raw pointer.
    ///
    /// # Safety
    /// `object` must be exclusively owned, `capacity <= slot_limbs`, and no other slice into
    /// `object`'s payload may be live.
    #[inline(always)]
    pub(crate) unsafe fn owned_words_mut<'a>(object: Gc<Self>, capacity: usize) -> &'a mut [u64] {
        // SAFETY: caller guarantees exclusive ownership and `capacity` fits inside the slot.
        unsafe { core::slice::from_raw_parts_mut(object.as_ptr().add(1).cast::<u64>(), capacity) }
    }

    /// Updates the limb count and sign of an exclusively owned inline-magnitude `BigInt` in place.
    ///
    /// # Safety
    /// `object` must be exclusively owned, `3 <= len <= slot_limbs`, and all `len` payload words
    /// have been initialized with `words[len - 1] != 0`.
    #[inline(always)]
    pub(crate) unsafe fn set_owned_magnitude(object: Gc<Self>, negative: bool, len: usize) {
        debug_assert!((3..=INLINE_LIMBS).contains(&len));
        let aux = len as u32 | if negative { NEGATIVE } else { 0 };
        // SAFETY: caller holds exclusive ownership of `object`.
        unsafe { (*object.header_ptr().as_ptr()).set_aux(aux) };
    }

    /// Rewrites an exclusively owned inline-magnitude object (a slot of at least three limbs)
    /// to hold `±(hi:lo)` in the heap form [`from_limbs`] gives such a value: inline `i128`,
    /// else a two-limb magnitude. Nothing is allocated.
    ///
    /// # Safety
    /// `object` must be exclusively owned and hold an inline magnitude of at least three limbs.
    pub(crate) unsafe fn set_owned_small(object: Gc<Self>, negative: bool, lo: u64, hi: u64) {
        let magnitude = u128::from(lo) | u128::from(hi) << 64;
        let inline = match i128::try_from(magnitude) {
            Ok(value) => Some(if negative { -value } else { value }),
            Err(_) if negative && magnitude == 1 << 127 => Some(i128::MIN),
            Err(_) => None,
        };
        // SAFETY: exclusive ownership; the slot holds at least three payload words.
        unsafe {
            match inline {
                Some(value) => {
                    write_inline(object, value);
                    (*object.header_ptr().as_ptr()).set_aux(0);
                }
                None => {
                    object.as_ptr().add(1).cast::<[u64; 2]>().write([lo, hi]);
                    (*object.header_ptr().as_ptr()).set_aux(2 | if negative { NEGATIVE } else { 0 });
                }
            }
        }
    }

    /// The low two's-complement word, without materializing an arbitrary-precision temporary.
    #[inline]
    pub fn low_u64(&self) -> u64 {
        if let Some(value) = self.inline() {
            return value as u64;
        }
        let (negative, low) = if let Some((negative, words)) = self.magnitude() {
            (negative, words[0])
        } else {
            let wide = self.wide().expect("wide integer");
            (wide.sign() == num_bigint::Sign::Minus, wide.iter_u64_digits().next().unwrap_or(0))
        };
        if negative { low.wrapping_neg() } else { low }
    }

    /// The arbitrary-precision payload of a value outside `i128`.
    #[inline]
    pub(crate) fn wide(&self) -> Option<&Integer> {
        (self.header.aux() == WIDE).then(|| {
            // SAFETY: `allocate_wide` wrote this aligned, immutable payload before setting
            // `WIDE`; it lives until this object is released.
            unsafe { &*self.payload().cast::<Integer>() }
        })
    }
}

/// Registers integer storage, integer methods and the non-subclassable bool methods.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<BigInt>();
    rt.set_builtin_layout(
        BuiltinType::Int,
        InstanceLayout {
            basic_size: INLINE_SIZE as u32,
            ..InstanceLayout::family(ObjKind::BigInt)
        },
    );
    rt.set_builtin_methods(BuiltinType::Int, methods::INT_METHODS);
    rt.set_builtin_methods(BuiltinType::Bool, methods::BOOL_METHODS);
    Ok(())
}

/// Constructs an exact int, using its immediate representation whenever possible.
#[inline]
pub fn from_i64(rt: &mut Rt, value: i64) -> PyResult<Value> {
    if let Some(value) = Value::int(value) {
        Ok(value)
    } else {
        allocate_python_inline(rt, i128::from(value))
    }
}

/// Constructs an exact int from a signed 128-bit integer, without memory outside the heap.
#[inline]
pub fn from_i128(rt: &mut Rt, value: i128) -> PyResult<Value> {
    if let Ok(small) = i64::try_from(value)
        && let Some(immediate) = Value::int(small)
    {
        return Ok(immediate);
    }
    allocate_python_inline(rt, value)
}

/// Constructs a canonical exact int from an arbitrary-precision result.
pub fn from_big(rt: &mut Rt, value: Integer) -> PyResult<Value> {
    if let Ok(small) = i128::try_from(&value) {
        return from_i128(rt, small);
    }
    let ty = rt.ty(BuiltinType::Int);
    allocate_wide(rt, ty, value)
}

/// A fresh `ty` integer holding 0 inline, never a shared small value: for callers that write
/// its payload words afterwards (trace allocations and their materialization on exit).
///
/// # Errors
/// Allocation failures.
pub fn new_zero_inline(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    if ty == rt.ty(BuiltinType::Int) {
        allocate_python_inline(rt, 0)
    } else {
        allocate_inline(rt, ty, 0)
    }
}

/// The smallest JS BigInt with a shared object ([`js_inline`]).
pub const SMALL_JS_BIGINT_MIN: i128 = -128;
/// How many consecutive JS BigInts from [`SMALL_JS_BIGINT_MIN`] have a shared object.
pub const SMALL_JS_BIGINTS: usize = 384;

/// The JS BigInt `value` of type `ty`: for a small value the one object this runtime shares
/// (created on first use; BigInts are immutable and compared by value, so sharing is
/// invisible to JS), else a fresh inline object.
fn js_inline(rt: &mut Rt, ty: Gc<Type>, value: i128) -> PyResult<Value> {
    let offset = value.wrapping_sub(SMALL_JS_BIGINT_MIN) as u128;
    if offset >= SMALL_JS_BIGINTS as u128 {
        return allocate_inline(rt, ty, value);
    }
    let index = offset as usize;
    let cached = rt.shared.get().consts.small_js_bigints[index];
    if !cached.is_unbound() && rt.type_of(cached) == ty {
        return Ok(cached);
    }
    let object = allocate_inline(rt, ty, value)?;
    if cached.is_unbound() {
        rt.shared.get_mut().consts.small_js_bigints[index] = object;
    }
    Ok(object)
}

/// Result representation for the shared exact integer kernels. Python canonicalizes small
/// values to immediates; JavaScript keeps the distinct primitive type at every precision.
#[derive(Clone, Copy)]
pub enum Output {
    /// Canonical Python int.
    Python,
    /// JS BigInt with this interpreter's primitive type.
    Js(Gc<Type>),
}

impl Output {
    /// The type of the results: `int`, or the JS BigInt type.
    #[inline]
    pub(crate) fn ty(self, rt: &Rt) -> Gc<Type> {
        match self {
            Self::Python => rt.ty(BuiltinType::Int),
            Self::Js(ty) => ty,
        }
    }

    /// Packs a signed machine integer directly in the chosen representation.
    #[inline]
    pub fn word(self, rt: &mut Rt, n: i128) -> PyResult<Value> {
        match self {
            Self::Python => from_i128(rt, n),
            Self::Js(ty) => js_inline(rt, ty, n),
        }
    }

    /// Packs a positive two-word product with its top bit set (outside signed i128).
    #[inline]
    pub(crate) fn high_unsigned(self, rt: &mut Rt, n: u128) -> PyResult<Value> {
        debug_assert!(n > i128::MAX as u128);
        let ty = self.ty(rt);
        if matches!(self, Self::Python) {
            let object = plain_digits(rt, ty, INLINE_SIZE)?;
            // SAFETY: the fresh allocation holds both product words. The magnitude tag
            // below, rather than the high bit of the payload, records its positive sign.
            unsafe { write_inline(object, n as i128) };
            set_magnitude(object, false, 2);
            Ok(Value::heap(Kind::BigInt, object.as_ptr()))
        } else {
            allocate_limbs(rt, ty, false, &[n as u64, (n >> 64) as u64])
        }
    }

    /// The int of `text`: one or more unsigned digits of the power-of-two `radix` (2 to 32,
    /// letters in either case), without a prefix. `None` when `text` is anything else.
    ///
    /// # Panics
    /// When `radix` is not a power of two from 2 to 32.
    pub fn from_pow2_digits(self, rt: &mut Rt, text: &[u8], radix: u32) -> Option<PyResult<Value>> {
        let bits = radix::digit_bits(radix).expect("power-of-two radix");
        if text.is_empty() {
            return None;
        }
        let capacity = radix::parse_capacity(text.len(), bits);
        let mut valid = false;
        // An invalid digit is found in the same pass; its unpublished result is dropped.
        let result = self.fill(rt, false, capacity, |out| {
            valid = radix::parse(text, bits, out);
            capacity
        });
        (valid || result.is_err()).then_some(result)
    }

    /// Packs an arbitrary-precision integer in the chosen representation.
    #[inline]
    pub fn big(self, rt: &mut Rt, n: Integer) -> PyResult<Value> {
        match self {
            Self::Python => from_big(rt, n),
            Self::Js(ty) => match i128::try_from(&n) {
                Ok(small) => js_inline(rt, ty, small),
                Err(_) => allocate_wide(rt, ty, n),
            },
        }
    }

    /// Loads a sign and little-endian base-2³² digits from a constant pool. Consume digits
    /// in place (also from unaligned cache records), without a text round trip.
    pub fn from_digits(self, rt: &mut Rt, negative: bool, mut digits: impl ExactSizeIterator<Item = u32>) -> PyResult<Value> {
        let words = digits.len().div_ceil(2);
        if words <= INLINE_LIMBS {
            return self.fill(rt, negative, words, |out| {
                for word in &mut *out {
                    *word = u64::from(digits.next().expect("digit pair"))
                        | (u64::from(digits.next().unwrap_or(0)) << 32);
                }
                words
            });
        }
        let sign = if negative { Sign::Minus } else { Sign::Plus };
        self.big(rt, Integer::new(sign, digits.collect()))
    }

    /// Preserves an operand already in the desired representation. Conversion across the
    /// language boundary copies the immutable magnitude, never another object's GC header.
    #[inline(always)]
    pub fn convert(self, rt: &mut Rt, value: Value) -> PyResult<Value> {
        if matches!(self, Self::Python) && (value.is_int() || value.is_bigint())
            || matches!(self, Self::Js(ty) if js_object(value).is_some() || rt.type_of(value) == ty)
        {
            return Ok(value);
        }
        if let Some(n) = operand_small(value) {
            return self.word(rt, n);
        }
        let mut low = [0; 2];
        if let Some((negative, words)) = limbs(&value, &mut low) {
            let result = self.fill(rt, negative, words.len(), |out| {
                out.copy_from_slice(words);
                words.len()
            });
            black_box(value);
            return result;
        }
        self.big(rt, to_big(value))
    }

    #[inline]
    pub(crate) fn fill(self, rt: &mut Rt, negative: bool, capacity: usize,
        fill: impl FnOnce(&mut [u64]) -> usize) -> PyResult<Value> {
        match self {
            Self::Python => from_fill::<false>(rt, rt.ty(BuiltinType::Int), negative, capacity, fill),
            Self::Js(ty) => from_fill::<true>(rt, ty, negative, capacity, fill),
        }
    }
}

/// Steps an exact heap integer by one, keeping the result heap-boxed even if it now fits
/// an immediate. JavaScript updates distinguish this representation from Number.
pub fn step_heap_int(rt: &mut Rt, value: Value, increment: bool) -> PyResult<Value> {
    let step = if increment { 1 } else { -1 };
    let ty = rt.ty(BuiltinType::Int);
    if let Some(result) = small(value).and_then(|value| value.checked_add(i128::from(step))) {
        return allocate_inline(rt, ty, result);
    }
    let mut result = to_big(value);
    result += step;
    if let Ok(small) = i128::try_from(&result) {
        allocate_inline(rt, ty, small)
    } else {
        allocate_wide(rt, ty, result)
    }
}

/// An integer type without trailing fields or a finalizer: both primitive types go
/// straight to their grant, keeping the size class and unreleased sweep policy.
#[inline(always)]
fn plain_digits(rt: &mut Rt, ty: Gc<Type>, size: usize) -> PyResult<Gc<BigInt>> {
    debug_assert_eq!(crate::instance::trailing_fields(ty.layout()), 0);
    debug_assert!(!ty.has_flags(TypeFlags::HAS_FINALIZER));
    // SAFETY: these objects keep only inline digits for their entire lifetime, and every
    // caller writes all published payload limbs before the next allocation or safepoint.
    let allocated =
        unsafe { rt.heap_mut().alloc_uninit_unreleased(ObjKind::BigInt, ty.as_ptr().cast(), size) };
    let header = allocated.map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    // SAFETY: the allocation above wrote the BigInt family header.
    Ok(unsafe { Gc::from_header(header) })
}

#[inline]
fn allocate_python_inline(rt: &mut Rt, value: i128) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::Int);
    let object = plain_digits(rt, ty, INLINE_SIZE)?;
    // SAFETY: this fresh inline object has two aligned payload words.
    unsafe { write_inline(object, value) };
    Ok(Value::heap(Kind::BigInt, object.as_ptr()))
}

/// # Safety
/// `object` has two writable payload words and is not yet published.
#[inline(always)]
const unsafe fn write_inline(object: Gc<BigInt>, value: i128) {
    // SAFETY: caller supplies exclusive access to the allocated payload.
    unsafe { object.as_ptr().add(1).cast::<[u64; 2]>().write([value as u64, (value >> 64) as u64]) };
}

/// A `ty` instance holding `value` inline: one heap allocation, nothing outside the heap.
#[inline]
fn allocate_inline(rt: &mut Rt, ty: Gc<Type>, value: i128) -> PyResult<Value> {
    let object = allocate_digits(rt, ty, INLINE_SIZE)?;
    // SAFETY: this fresh allocation has space for two aligned words after the header.
    unsafe { write_inline(object, value) };
    Ok(object.value(rt))
}

/// A `ty` instance holding `value`, which does not fit `i128`.
fn allocate_wide(rt: &mut Rt, ty: Gc<Type>, value: Integer) -> PyResult<Value> {
    let digits = value.iter_u64_digits();
    let len = digits.len();
    if len <= INLINE_LIMBS {
        let object = allocate_magnitude(rt, ty, len)?;
        // SAFETY: just allocated with `len` limbs; nothing allocates below.
        let words = unsafe { tail(object, len) };
        for (slot, word) in words.iter_mut().zip(digits) {
            *slot = word;
        }
        set_magnitude(object, value.sign() == Sign::Minus, len);
        return Ok(object.value(rt));
    }
    debug_assert!(
        i128::try_from(&value).is_err(),
        "inline-range value stored wide"
    );
    let external = digit_bytes(&value);
    // SAFETY: we initialize the wide content and its tag before anything can collect.
    let object = unsafe { rt.alloc_uninit::<BigInt>(ty, WIDE_SIZE) }?;
    // SAFETY: the allocation has an aligned, uninitialized Integer-sized tail; no
    // references to the payload or aux word exist and no collection intervenes.
    unsafe {
        object.as_ptr().add(1).cast::<Integer>().write(value);
        (*object.header_ptr().as_ptr()).set_aux(WIDE);
    }
    rt.heap_mut().note_external_alloc(external);
    Ok(object.value(rt))
}

/// The value of an int or bool (int subclass instances included) when it fits `i128`;
/// `None` for larger values and for non-integers.
#[inline(always)]
pub fn small(value: Value) -> Option<i128> {
    if value.is_int_or_bool() {
        return Some(i128::from(value.as_int()));
    }
    python_object(value)?.inline()
}

/// Python `int` storage, including Python subclasses but excluding unrelated primitives
/// which use integer digits. Exact Python heap ints need only their dedicated tag check.
#[inline]
pub fn python_object(value: Value) -> Option<Gc<BigInt>> {
    let object = Gc::<BigInt>::downcast(value)?;
    (value.is_bigint() || object.ty().has_flags(TypeFlags::INT_SUBCLASS)).then_some(object)
}

/// The JS primitive is the sole user of integer storage without Python `int` ancestry.
#[inline]
pub fn js_object(value: Value) -> Option<Gc<BigInt>> {
    if !value.is_obj() { return None; }
    let object = Gc::<BigInt>::downcast(value)?;
    (!object.ty().has_flags(TypeFlags::INT_SUBCLASS)).then_some(object)
}

/// Gets a JS BigInt's low two's-complement word without materializing its magnitude.
#[inline]
pub fn js_low_word(value: Value) -> Option<u64> {
    Some(js_object(value)?.low_u64())
}

#[inline]
fn storage(value: &Value) -> Option<&BigInt> {
    let object = Gc::<BigInt>::downcast(*value)?;
    // SAFETY: the borrowed value roots the immutable, non-moving payload.
    Some(unsafe { &*object.as_ptr() })
}

/// Machine-sized operand of an integer kernel, including a JS BigInt's integer payload.
#[inline]
pub fn operand_small(value: Value) -> Option<i128> {
    if value.is_int_or_bool() {
        Some(i128::from(value.as_int()))
    } else {
        storage(&value)?.inline()
    }
}

/// Most 64-bit limbs stored inline inside a small-object `BigInt` (fitting GC's 8192-byte
/// arena size classes without external allocations or release callbacks); larger ints own a
/// `num-bigint` value (`WIDE`).
pub(crate) const INLINE_LIMBS: usize = (8192 - size_of::<BigInt>()) / size_of::<u64>();
const _: () = assert!(INLINE_LIMBS == 1022);

/// Limb limit for fixed-stack schoolbook multiply, square, and Knuth division scratch buffers.
pub(crate) const MEDIUM_LIMBS: usize = 16;

/// The sign and normalized little-endian limbs of an int or bool whose digits need no
/// external buffer: a value within `i128` is expanded into `scratch`, an inline magnitude is
/// borrowed from its object. `None` for wide ints and non-integers.
#[inline(always)]
pub(crate) fn limbs<'a>(value: &'a Value, scratch: &'a mut [u64; 2]) -> Option<(bool, &'a [u64])> {
    if value.is_int_or_bool() {
        Some(small_limbs(i128::from(value.as_int()), scratch))
    } else {
        storage(value)?.limbs(scratch)
    }
}

/// [`limbs`] for a value already known to be an exact Python `int` (immediate or `BigInt` tag).
#[inline(always)]
pub(crate) fn exact_limbs<'a>(value: &'a Value, scratch: &'a mut [u64; 2]) -> Option<(bool, &'a [u64])> {
    if value.is_int() {
        Some(small_limbs(i128::from(value.as_int()), scratch))
    } else {
        let object = Gc::<BigInt>::exact(*value)?;
        // SAFETY: `value` roots the immutable, non-moving payload.
        unsafe { &*object.as_ptr() }.limbs(scratch)
    }
}

#[inline]
fn small_limbs(small: i128, scratch: &mut [u64; 2]) -> (bool, &[u64]) {
    let magnitude = small.unsigned_abs();
    *scratch = [magnitude as u64, (magnitude >> 64) as u64];
    let len = magnitude.bit_width().div_ceil(64) as usize;
    (small < 0, &scratch[..len])
}

/// The magnitude's length in bits, without building a `num_bigint` temporary.
pub fn magnitude_bits(value: Value) -> u64 {
    let mut scratch = [0; 2];
    if let Some((_, words)) = limbs(&value, &mut scratch) {
        return words.last().map_or(0, |word| {
            (words.len() as u64 - 1) * 64 + u64::from(word.bit_width())
        });
    }
    storage(&value)
        .expect("integer storage")
        .wide()
        .expect("wide integer")
        .bits()
}

/// Writes a normalized magnitude into `out` in little-endian base-2³⁰ digits.
pub fn write_30bit_digits(value: Value, out: &mut [core::mem::MaybeUninit<u32>]) {
    let mut scratch = [0; 2];
    if let Some((_, words)) = limbs(&value, &mut scratch) {
        pack_30bit_digits::<64>(words.iter().copied(), out);
    } else {
        let number = Gc::<BigInt>::downcast(value).expect("integer storage");
        let wide = number.wide().expect("wide integer");
        pack_30bit_digits::<32>(wide.magnitude().iter_u32_digits().map(u64::from), out);
    }
}

fn pack_30bit_digits<const WIDTH: u32>(
    words: impl Iterator<Item = u64>,
    out: &mut [core::mem::MaybeUninit<u32>],
) {
    let mut out = out.iter_mut();
    let mut pending = 0_u128;
    let mut bits = 0;
    for word in words {
        pending |= u128::from(word) << bits;
        bits += WIDTH;
        while bits >= 30 {
            let Some(digit) = out.next() else { return };
            digit.write(pending as u32 & ((1 << 30) - 1));
            pending >>= 30;
            bits -= 30;
        }
    }
    if let Some(digit) = out.next() {
        digit.write(pending as u32);
    }
}

/// An exact int of `capacity` zeroed limbs that owns nothing outside the heap, still in the
/// inline `i128` form (`aux` 0) until the caller tags it.
#[inline]
fn allocate_magnitude(rt: &mut Rt, ty: Gc<Type>, capacity: usize) -> PyResult<Gc<BigInt>> {
    allocate_digits(rt, ty, size_of::<BigInt>() + capacity.max(2) * size_of::<u64>())
}

// Fixed-size callers pass the byte size directly. Inlining through the grant path folds
// its size-class lookup and lets the kernel's full-width writes subsume payload zeroing.
#[inline(always)]
fn allocate_digits(rt: &mut Rt, ty: Gc<Type>, size: usize) -> PyResult<Gc<BigInt>> {
    if crate::instance::trailing_fields(ty.layout()) == 0 && !ty.has_flags(TypeFlags::HAS_FINALIZER) {
        return plain_digits(rt, ty, size);
    }
    allocate_subclass_digits(rt, ty, size)
}

// Keep the runtime-layout allocator out of the fixed-size primitive grant paths.
#[cold]
fn allocate_subclass_digits(rt: &mut Rt, ty: Gc<Type>, size: usize) -> PyResult<Gc<BigInt>> {
    // SAFETY: the inline forms (`aux` 0 or a limb count) own nothing outside the heap, and
    // an object never becomes wide in place.
    unsafe { rt.alloc_unreleased::<BigInt>(ty, size) }
}

/// The `capacity` limbs after the header of a fresh [`allocate_magnitude`] object.
///
/// # Safety
/// `object` came from `allocate_magnitude(.., capacity)` and is not yet published; the
/// slice is not used past the next allocation.
#[inline(always)]
const unsafe fn tail<'a>(object: Gc<BigInt>, capacity: usize) -> &'a mut [u64] {
    // SAFETY: the allocated tail holds at least `capacity` aligned words nothing else refers to.
    unsafe { core::slice::from_raw_parts_mut(object.as_ptr().add(1).cast::<u64>(), capacity) }
}

/// Tags a fresh inline-magnitude object with its limb count and sign.
#[inline(always)]
fn set_magnitude(object: Gc<BigInt>, negative: bool, len: usize) {
    let aux = len as u32 | if negative { NEGATIVE } else { 0 };
    // SAFETY: the object is fresh and unpublished; no reference to its header exists.
    unsafe { (*object.header_ptr().as_ptr()).set_aux(aux) };
}

fn allocate_limbs(rt: &mut Rt, ty: Gc<Type>, negative: bool, words: &[u64]) -> PyResult<Value> {
    let object = allocate_magnitude(rt, ty, words.len())?;
    // SAFETY: just allocated with `words.len()` limbs; nothing allocates below.
    unsafe { tail(object, words.len()) }.copy_from_slice(words);
    set_magnitude(object, negative, words.len());
    Ok(object.value(rt))
}

/// Product of two nonempty normalized magnitudes with `4..=MEDIUM_LIMBS` total
/// limbs. At least `capacity - 1` limbs are significant, so exactly one in-heap
/// magnitude is needed, with no search for the leading limb or scalar result.
pub(crate) fn inline_product(rt: &mut Rt, ty: Gc<Type>, negative: bool, a: &[u64], b: &[u64]) -> PyResult<Value> {
    let capacity = a.len() + b.len();
    debug_assert!((4..=MEDIUM_LIMBS).contains(&capacity) && !a.is_empty() && !b.is_empty());
    product_result(rt, ty, negative, capacity, |dest| { magnitude::mul(a, b, dest); })
}

/// A normalized four-word pair produces seven or eight limbs of either sign; one borrowed
/// magnitude for both factors is squared.
pub(crate) fn product4<const JS: bool>(rt: &mut Rt, ty: Gc<Type>, negative: bool, a: &[u64; 4], b: &[u64; 4]) -> PyResult<Value> {
    if ptr::eq(a, b) {
        return fixed_magnitude::<8, JS>(rt, ty, negative, |dest| *dest = magnitude::square4(a));
    }
    fixed_magnitude::<8, JS>(rt, ty, negative, |dest| *dest = magnitude::mul4(a, b))
}

/// The sum of two normalized four-limb magnitudes of one sign: four or five limbs.
pub(crate) fn sum4<const JS: bool>(rt: &mut Rt, ty: Gc<Type>, negative: bool, a: &[u64; 4], b: &[u64; 4]) -> PyResult<Value> {
    fixed_magnitude::<5, JS>(rt, ty, negative, |dest| *dest = magnitude::add4(a, b))
}

/// A positive square of a normalized magnitude with at least two limbs.
pub(crate) fn js_square_words(rt: &mut Rt, ty: Gc<Type>, a: &[u64]) -> PyResult<Value> {
    debug_assert!(a.len() >= 2);
    if let Some(four) = a.as_array::<4>() {
        return fixed_magnitude::<8, true>(rt, ty, false, |dest| *dest = magnitude::square4(four));
    }
    variable_square_words(rt, ty, a)
}

// Keep the variable-width scratch frame off the four-word path.
#[inline(never)]
fn variable_square_words(rt: &mut Rt, ty: Gc<Type>, a: &[u64]) -> PyResult<Value> {
    if a.len() > MEDIUM_LIMBS {
        return product_limbs::<true>(rt, ty, false, a, a, true);
    }
    let capacity = a.len() * 2;
    if capacity <= MEDIUM_LIMBS {
        return product_result(rt, ty, false, capacity, |dest| { magnitude::variable_square(a, dest); });
    }
    from_fill::<true>(rt, ty, false, capacity, |dest| magnitude::variable_square(a, dest))
}

/// Product (or square when `square` is true) of two nonempty normalized magnitudes whose
/// combined capacity is at least 4 limbs (so the result never folds back to `i128`).
/// Computes straight into the new GC object when the product fits [`INLINE_LIMBS`].
pub(crate) fn product_limbs<const JS: bool>(
    rt: &mut Rt,
    ty: Gc<Type>,
    negative: bool,
    a: &[u64],
    b: &[u64],
    square: bool,
) -> PyResult<Value> {
    let capacity = a.len() + b.len();
    debug_assert!(capacity >= 4 && !a.is_empty() && !b.is_empty());
    if capacity <= INLINE_LIMBS {
        let object = if JS {
            allocate_magnitude(rt, ty, capacity)?
        } else {
            plain_digits(rt, ty, size_of::<BigInt>() + capacity * size_of::<u64>())?
        };
        // SAFETY: freshly allocated with `capacity` limbs; the kernel cannot collect.
        let dest = unsafe { tail(object, capacity) };
        if square {
            magnitude::sqr_large(a, dest);
        } else {
            magnitude::mul_large(a, b, dest);
        }
        let len = capacity - usize::from(dest[capacity - 1] == 0);
        debug_assert!(len >= 3 && dest[len - 1] != 0);
        set_magnitude(object, negative, len);
        return Ok(if JS {
            object.value(rt)
        } else {
            Value::heap(Kind::BigInt, object.as_ptr())
        });
    }
    let mag = if square {
        magnitude::sqr_limbs_big(a)
    } else {
        magnitude::mul_limbs_big(a, b)
    };
    let sign = if negative { Sign::Minus } else { Sign::Plus };
    allocate_wide(rt, ty, Integer::from_biguint(sign, mag))
}

/// Pack an already-reduced four-word magnitude. Small residues use the usual word cache,
/// not a four-limb slot, while full-width residues have a constant allocation size.
pub(crate) fn four_words<const JS: bool>(rt: &mut Rt, ty: Gc<Type>, negative: bool, words: [u64; 4]) -> PyResult<Value> {
    if words[3] | words[2] == 0 {
        return from_limbs::<JS>(rt, ty, negative, &words[..2]);
    }
    fixed_magnitude::<4, JS>(rt, ty, negative, |dest| *dest = words)
}

/// Nonzero word times a normalized four-limb magnitude: the result has four
/// or five limbs. Both the size class and the multiply width are constant.
pub(crate) fn scaled_four_words<const JS: bool>(
    rt: &mut Rt, ty: Gc<Type>, negative: bool, a: &[u64; 4], word: u64,
) -> PyResult<Value> {
    debug_assert_ne!(word, 0);
    fixed_magnitude::<5, JS>(rt, ty, negative, |dest| { magnitude::mul_word(a, word, dest); })
}

/// Fill a fixed-size slot whose result needs exactly `N` or `N-1` limbs,
/// both outside the scalar forms. Only the final word determines its count. Python's `int`
/// (not `JS`) is a plain digit type with a known value tag.
#[inline(always)]
fn fixed_magnitude<const N: usize, const JS: bool>(rt: &mut Rt, ty: Gc<Type>, negative: bool,
    fill: impl FnOnce(&mut [u64; N])) -> PyResult<Value> {
    let size = size_of::<BigInt>() + size_of::<[u64; N]>();
    let object = if JS { allocate_digits(rt, ty, size)? } else { plain_digits(rt, ty, size)? };
    // SAFETY: the fresh object has exactly this many writable tail words; fill cannot collect.
    let dest = unsafe { &mut *object.as_ptr().add(1).cast::<[u64; N]>() };
    fill(dest);
    set_magnitude(object, negative, N - usize::from(dest[N - 1] == 0));
    Ok(if JS { object.value(rt) } else { Value::heap(Kind::BigInt, object.as_ptr()) })
}

#[inline(always)]
fn product_result(rt: &mut Rt, ty: Gc<Type>, negative: bool, capacity: usize,
    fill: impl FnOnce(&mut [u64])) -> PyResult<Value> {
    let object = allocate_magnitude(rt, ty, capacity)?;
    // SAFETY: freshly allocated with this capacity; the kernel cannot collect.
    let dest = unsafe { tail(object, capacity) };
    fill(dest);
    let len = capacity - usize::from(dest[capacity - 1] == 0);
    set_magnitude(object, negative, len);
    Ok(object.value(rt))
}

/// Allocates a tagged inline magnitude of `len` limbs (`3..=INLINE_LIMBS`) and returns the
/// boxed value alongside its uninitialized limb slice. The caller must write all `len` words
/// (with `words[len - 1] != 0`) before any allocation or safepoint.
#[inline(always)]
pub(crate) fn alloc_exact_magnitude<'a, const JS: bool>(
    rt: &'a mut Rt,
    ty: Gc<Type>,
    negative: bool,
    len: usize,
) -> PyResult<(Value, &'a mut [u64])> {
    debug_assert!((3..=INLINE_LIMBS).contains(&len));
    let object = if JS {
        allocate_magnitude(rt, ty, len)?
    } else {
        plain_digits(rt, ty, size_of::<BigInt>() + len * size_of::<u64>())?
    };
    set_magnitude(object, negative, len);
    let boxed = if JS {
        object.value(rt)
    } else {
        Value::heap(Kind::BigInt, object.as_ptr())
    };
    // SAFETY: just allocated with `len` limbs; `words` dies before the next allocation.
    let words = unsafe { tail(object, len) };
    Ok((boxed, words))
}

/// Packs a signed two-limb normalized magnitude (`hi != 0`) into an exact `int` or JS `BigInt`.
#[inline(always)]
pub(crate) fn from_two_unsigned<const JS: bool>(
    rt: &mut Rt,
    out: Output,
    negative: bool,
    lo: u64,
    hi: u64,
) -> PyResult<Value> {
    debug_assert_ne!(hi, 0);
    if hi >> 63 == 0 {
        let magnitude = (u128::from(hi) << 64 | u128::from(lo)) as i128;
        return out.word(rt, if negative { -magnitude } else { magnitude });
    }
    if negative && hi == (1 << 63) && lo == 0 {
        return out.word(rt, i128::MIN);
    }
    let ty = out.ty(rt);
    let object = if JS {
        allocate_digits(rt, ty, INLINE_SIZE)?
    } else {
        plain_digits(rt, ty, INLINE_SIZE)?
    };
    // SAFETY: `object` has two aligned payload words and is unpublished.
    unsafe { write_inline(object, (u128::from(hi) << 64 | u128::from(lo)) as i128) };
    set_magnitude(object, negative, 2);
    Ok(if JS {
        object.value(rt)
    } else {
        Value::heap(Kind::BigInt, object.as_ptr())
    })
}

/// Out-of-line spill buffer for [`from_fill`] when `capacity` exceeds [`INLINE_LIMBS`].
#[cold]
#[inline(never)]
fn from_fill_wide<const JS: bool>(
    rt: &mut Rt,
    ty: Gc<Type>,
    negative: bool,
    capacity: usize,
    fill: impl FnOnce(&mut [u64]) -> usize,
) -> PyResult<Value> {
    let mut words = vec![0_u64; capacity];
    let len = fill(&mut words[..capacity]);
    from_limbs::<JS>(rt, ty, negative, &words[..len])
}

/// The exact int `±m`, where `fill` writes the magnitude `m` into `capacity` limbs (least
/// significant first, initializing every limb up to its returned length; high zero limbs
/// allowed). Within [`INLINE_LIMBS`] limbs `fill` computes straight into the new object,
/// which is then trimmed, or reused in the `i128` form; it must not allocate.
#[inline(always)]
pub(crate) fn from_fill<const JS: bool>(
    rt: &mut Rt,
    ty: Gc<Type>,
    negative: bool,
    capacity: usize,
    fill: impl FnOnce(&mut [u64]) -> usize,
) -> PyResult<Value> {
    if capacity <= 2 {
        let mut words = [0; 2];
        let len = fill(&mut words[..capacity]);
        return from_limbs::<JS>(rt, ty, negative, &words[..len]);
    }
    if capacity > INLINE_LIMBS {
        return from_fill_wide::<JS>(rt, ty, negative, capacity, fill);
    }
    let object = if JS {
        allocate_magnitude(rt, ty, capacity)?
    } else {
        plain_digits(rt, ty, size_of::<BigInt>() + capacity * size_of::<u64>())?
    };
    let boxed = if JS { object.value(rt) } else { Value::heap(Kind::BigInt, object.as_ptr()) };
    // SAFETY: just allocated with `capacity` limbs; `words` dies before the next allocation.
    let words = unsafe { tail(object, capacity) };
    let mut len = fill(words);
    // Arithmetic kernels usually return an already normalized result. Read
    // the low i128 words only for a result that can actually use them.
    while len > 0 && words[len - 1] == 0 {
        len -= 1;
    }
    if len > 2 {
        set_magnitude(object, negative, len);
        return Ok(boxed);
    }
    // `fill` may leave stale limbs past the length it returns.
    let low = if len > 0 { words[0] } else { 0 };
    let high = if len > 1 { words[1] } else { 0 };
    if high >> 63 != 0 && !(negative && high == 1 << 63 && low == 0) {
        set_magnitude(object, negative, len);
        return Ok(boxed);
    }
    // Within `i128` (the magnitude is at most 2**127, and exactly that only when negative):
    // an immediate, or this object in the inline form it was allocated in.
    let magnitude = (u128::from(high) << 64 | u128::from(low)) as i128;
    let value = if negative {
        magnitude.wrapping_neg()
    } else {
        magnitude
    };
    if !JS && let Ok(small) = i64::try_from(value)
        && let Some(immediate) = Value::int(small)
    {
        return Ok(immediate);
    }
    words[0] = value as u64;
    words[1] = (value >> 64) as u64;
    Ok(boxed)
}

/// The exact int `±digits` (least significant limb first, high zero limbs allowed).
pub(crate) fn from_limbs<const JS: bool>(rt: &mut Rt, ty: Gc<Type>, negative: bool, digits: &[u64]) -> PyResult<Value> {
    let len = digits
        .iter()
        .rposition(|&digit| digit != 0)
        .map_or(0, |i| i + 1);
    let digits = &digits[..len];
    if len <= 2 {
        let magnitude = u128::from(digits.first().copied().unwrap_or(0))
            | u128::from(digits.get(1).copied().unwrap_or(0)) << 64;
        if let Ok(value) = i128::try_from(magnitude) {
            let n = if negative { -value } else { value };
            return if JS { js_inline(rt, ty, n) } else { from_i128(rt, n) };
        }
        if negative && magnitude == 1 << 127 {
            return allocate_inline(rt, ty, i128::MIN);
        }
    }
    if len <= INLINE_LIMBS {
        return allocate_limbs(rt, ty, negative, digits);
    }
    allocate_wide(rt, ty, integer_from_limbs(negative, digits))
}

fn integer_from_limbs(negative: bool, digits: &[u64]) -> Integer {
    let sign = if negative { Sign::Minus } else { Sign::Plus };
    Integer::from_biguint(sign, magnitude::big_from_limbs(digits))
}

/// Constructs an int or subtype from validated, normalized, least-significant-first 30-bit digits.
pub fn from_30bit_digits(
    rt: &mut Rt,
    ty: Gc<Type>,
    negative: bool,
    digits: &[u32],
) -> PyResult<Value> {
    if digits.len() <= 5 {
        let magnitude = digits.iter().rev().try_fold(0_u128, |value, &digit| {
            (value <= u128::MAX >> 30).then(|| (value << 30) | u128::from(digit))
        });
        if let Some(magnitude) = magnitude
            && (magnitude <= i128::MAX as u128 || (negative && magnitude == 1 << 127))
        {
            let signed = if negative {
                (magnitude as i128).wrapping_neg()
            } else {
                magnitude as i128
            };
            return if ty == rt.ty(BuiltinType::Int) {
                from_i128(rt, signed)
            } else {
                allocate_inline(rt, ty, signed)
            };
        }
    }

    let capacity = (digits.len() * 30).div_ceil(64);
    if capacity <= INLINE_LIMBS {
        let object = allocate_magnitude(rt, ty, capacity)?;
        // SAFETY: this fresh allocation has room for `capacity` words and isn't published.
        let out = unsafe { tail(object, capacity) };
        let mut count = 0;
        unpack_30bit_digits::<64>(digits, |word| {
            out[count] = word;
            count += 1;
        });
        let len = if out[count - 1] == 0 {
            count - 1
        } else {
            count
        };
        set_magnitude(object, negative, len);
        return Ok(object.value(rt));
    }

    let mut words = Vec::with_capacity((digits.len() * 30).div_ceil(32));
    unpack_30bit_digits::<32>(digits, |word| words.push(word as u32));
    let sign = if negative { Sign::Minus } else { Sign::Plus };
    allocate_wide(rt, ty, Integer::new(sign, words))
}

fn unpack_30bit_digits<const WIDTH: u32>(digits: &[u32], mut write: impl FnMut(u64)) {
    let mut pending = 0_u128;
    let mut bits = 0;
    for &digit in digits {
        pending |= u128::from(digit) << bits;
        bits += 30;
        if bits >= WIDTH {
            let word = pending as u64;
            write(if WIDTH == 64 {
                word
            } else {
                u64::from(word as u32)
            });
            pending >>= WIDTH;
            bits -= WIDTH;
        }
    }
    if bits != 0 {
        write(pending as u64);
    }
}

/// An exact Python integer within `i128`, excluding bool, subclasses and JS BigInt.
#[inline(always)]
pub fn exact_small(value: Value) -> Option<i128> {
    if value.is_int() {
        Some(i128::from(value.as_int()))
    } else {
        Gc::<BigInt>::exact(value)?.inline()
    }
}

/// The order of two exact ints (immediate or `BigInt`-tagged) when it needs no allocation:
/// both fit `i128`. `None` for other operands or a value outside `i128`.
#[inline]
pub fn exact_order(x: Value, y: Value) -> Option<Ordering> {
    Some(exact_small(x)?.cmp(&exact_small(y)?))
}

/// Equality for two `BigInt`-tagged operands, without allocating digit views or invoking
/// Python. Unlike raw object identity, two separately boxed equal keys compare equal.
#[inline]
pub fn exact_bigint_eq(a: Value, b: Value) -> bool {
    let a = Gc::<BigInt>::exact(a).expect("exact heap int");
    let b = Gc::<BigInt>::exact(b).expect("exact heap int");
    let aux = a.header.aux();
    // Storage ranges are disjoint: signed i128, signed normalized inline magnitudes
    // outside i128, then external digits beyond MEDIUM_LIMBS.
    if aux != b.header.aux() {
        return false;
    }
    if aux == 0 {
        // Compare scalar words rather than arrays, which may lower to a memcmp call.
        // SAFETY: both aux words select the initialized pair of inline payload words.
        let ([al, ah], [bl, bh]) = unsafe {
            (a.payload().cast::<[u64; 2]>().read(), b.payload().cast::<[u64; 2]>().read())
        };
        return (al ^ bl) | (ah ^ bh) == 0;
    }
    if aux == WIDE {
        return a.wide() == b.wide();
    }
    a.magnitude() == b.magnitude()
}

/// Copies an int or bool's mathematical value, including int subclass instances.
pub fn to_big(value: Value) -> Integer {
    with_big(value, Integer::clone)
}

/// Borrows the arbitrary-precision payload or converts an inline integer for a backend operation.
pub fn with_big<T>(value: Value, f: impl FnOnce(&Integer) -> T) -> T {
    if let Some(small) = operand_small(value) {
        return f(&Integer::from(small));
    }
    let object = storage(&value).expect("integer storage");
    let result = if let Some((negative, words)) = object.magnitude() {
        f(&integer_from_limbs(negative, words))
    } else {
        f(object.wide().expect("wide integer"))
    };
    // A pointer to the payload is not a root; keep the owning header live across `f`.
    black_box(value);
    result
}

/// Converts any integer instance to an exact, canonical int.
pub fn to_exact(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_int() || value.is_bigint() {
        return Ok(value);
    }
    if value.is_bool() {
        return from_i64(rt, value.as_int());
    }
    match small(value) {
        Some(small) => from_i128(rt, small),
        None => from_big(rt, to_big(value)),
    }
}

/// The signed 64-bit value, or `None` when the integer is outside that range.
#[inline]
pub fn to_i64(value: Value) -> Option<i64> {
    if value.is_int_or_bool() {
        Some(value.as_int())
    } else {
        i64::try_from(python_object(value)?.inline()?).ok()
    }
}

/// The signed machine-sized value, or `None` when the integer is outside that range.
#[inline]
pub(crate) fn to_isize(value: Value) -> Option<isize> {
    isize::try_from(to_i64(value)?).ok()
}

/// True if an integer is strictly negative.
pub fn is_negative(value: Value) -> bool {
    if value.is_int_or_bool() {
        value.as_int() < 0
    } else {
        storage(&value).is_some_and(|object| match object.inline() {
            Some(small) => small < 0,
            None => object.magnitude().map_or_else(
                || object.wide().is_some_and(|v| v.sign() == Sign::Minus),
                |(negative, _)| negative,
            ),
        })
    }
}

/// Converts a bigint to i64 without allocating a temporary digit buffer.
pub fn integer_i64(value: &Integer) -> Option<i64> {
    let mut digits = value.iter_u64_digits();
    let magnitude = digits.next().unwrap_or(0);
    if digits.next().is_some() {
        return None;
    }
    match value.sign() {
        Sign::Minus if magnitude == 1_u64 << 63 => Some(i64::MIN),
        Sign::Minus => i64::try_from(magnitude).ok().map(|value| -value),
        _ => i64::try_from(magnitude).ok(),
    }
}

/// Decimal digits without applying the configurable integer conversion limit.
pub fn decimal_text(value: Value) -> String {
    if let Some(small) = operand_small(value) {
        return small.to_string();
    }
    let mut scratch = [0; 2];
    if let Some((negative, words)) = limbs(&value, &mut scratch) {
        let text = magnitude::decimal_text(negative, words);
        // `words` borrows the payload, which only `value` keeps alive.
        black_box(value);
        return text;
    }
    with_big(value, |number| {
        magnitude::decimal_text(number.sign() == Sign::Minus, &number.magnitude().to_u64_digits())
    })
}

/// The exact product of two arbitrary-precision integers, through x2's multiplication
/// kernels.
pub fn multiply(x: &Integer, y: &Integer) -> Integer {
    Integer::from_biguint(x.sign() * y.sign(), magnitude::multiply(x.magnitude(), y.magnitude()))
}

/// Parses ASCII digits (with an optional leading sign) in `radix`, using x2's
/// divide-and-conquer decimal parser for long base-10 inputs.
pub fn parse_integer(text: &[u8], radix: u32) -> Option<Integer> {
    magnitude::parse_integer(text, radix)
}

/// Lower-case, unsigned magnitude digits in radix 2, 8 or 16, without a prefix.
pub fn radix_text(value: Value, radix: u32) -> String {
    let bits = match radix {
        2 | 8 | 16 => radix.trailing_zeros(),
        _ => unreachable!("formatting radix"),
    };
    let text = with_pow2_digits(value, bits, |words, len| {
        let mut text = vec![0; len];
        radix::write(words, bits, &mut text);
        text
    });
    String::from_utf8(text).expect("ASCII digits")
}

/// `value`'s text in `radix` (2 to 36): lowercase digits after a `-` when negative, `0` for
/// zero, as JavaScript's `BigInt.prototype.toString` and Python's unprefixed formats write
/// it. Power-of-two radixes print the limbs directly.
pub fn radix_string(rt: &mut Rt, value: Value, radix: u32) -> PyResult<Value> {
    let Some(bits) = radix::digit_bits(radix) else {
        let text = if radix == 10 { decimal_text(value) } else { with_big(value, |n| n.to_str_radix(radix)) };
        return string::from_str(rt, &text);
    };
    let sign = usize::from(is_negative(value));
    with_pow2_digits(value, bits, |words, len| {
        string::from_ascii_fn(rt, sign + len, |out| {
            out[..sign].fill(b'-');
            radix::write(words, bits, &mut out[sign..]);
        })
    })
}

/// Calls `f` with `value`'s magnitude limbs (least significant first, normalized) and the
/// number of digits of `bits` bits each that print them.
fn with_pow2_digits<T>(value: Value, bits: u32, f: impl FnOnce(&[u64], usize) -> T) -> T {
    let mut scratch = [0; 2];
    if let Some((_, words)) = limbs(&value, &mut scratch) {
        let result = f(words, radix::digit_count(words, bits));
        // `words` may borrow the payload; keep its owner live across `f`.
        black_box(value);
        return result;
    }
    with_big(value, |number| {
        let words = number.magnitude().to_u64_digits();
        f(&words, radix::digit_count(&words, bits))
    })
}

/// Python decimal representation with the runtime's integer-string digit limit.
pub fn repr(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(small) = small(value) {
        return small_repr(rt, small);
    }
    let limit = rt.shared().int_max_str_digits;
    if limit != 0
        && u128::from(with_big(value, Integer::bits).saturating_sub(1)) * 1233 / 4096
            > limit as u128
    {
        check_digit_limit(rt, limit + 1, DigitDirection::Output)?;
    }
    let text = decimal_text(value);
    check_digit_limit(
        rt,
        text.len() - usize::from(text.starts_with('-')),
        DigitDirection::Output,
    )?;
    string::from_str(rt, &text)
}

/// The decimal text of an `i128`-range int, written straight into the new string. Python
/// cannot set a digit limit below 640, but the runtime field may hold any value, so the
/// limit is still checked.
fn small_repr(rt: &mut Rt, value: i128) -> PyResult<Value> {
    let limit = rt.shared().int_max_str_digits;
    if limit != 0 && limit < 39 {
        cold_path();
        let digits = value.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1;
        check_digit_limit(rt, digits, DigitDirection::Output)?;
    }
    decimal_string(rt, value)
}

/// Render a signed integer directly into a canonical Latin-1 string. Language-level
/// output digit limits, when present, must already have been enforced by the caller.
pub fn decimal_string(rt: &mut Rt, value: i128) -> PyResult<Value> {
    if let Ok(small) = i64::try_from(value) {
        return string::from_i64(rt, small);
    }
    let mut buffer = [0_u8; 40];
    string::from_latin1(rt, decimal_ascii_wide(value, &mut buffer))
}

/// The decimal text of `value` (with a leading `-` when negative), written at the end of
/// `buffer`.
pub(crate) fn decimal_ascii(value: i64, buffer: &mut [u8; 20]) -> &[u8] {
    let mut at = buffer.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        at -= 1;
        buffer[at] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        at -= 1;
        buffer[at] = b'-';
    }
    &buffer[at..]
}

/// [`decimal_ascii`] for an `i128`: 19-digit groups are peeled with one 128-bit division
/// each until the rest fits `u64`.
fn decimal_ascii_wide(value: i128, buffer: &mut [u8; 40]) -> &[u8] {
    const GROUP: u128 = 10_u128.pow(19);
    let mut at = buffer.len();
    let mut magnitude = value.unsigned_abs();
    while magnitude > u128::from(u64::MAX) {
        let mut group = (magnitude % GROUP) as u64;
        magnitude /= GROUP;
        for _ in 0..19 {
            at -= 1;
            buffer[at] = b'0' + (group % 10) as u8;
            group /= 10;
        }
    }
    // Two digits per division halve the dependency chain on `low`.
    let mut low = magnitude as u64;
    while low >= 100 {
        let pair = (low % 100) as usize * 2;
        low /= 100;
        at -= 2;
        buffer[at..at + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    }
    if low >= 10 {
        let pair = low as usize * 2;
        at -= 2;
        buffer[at..at + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    } else {
        at -= 1;
        buffer[at] = b'0' + low as u8;
    }
    if value < 0 {
        at -= 1;
        buffer[at] = b'-';
    }
    &buffer[at..]
}

/// `"00"`, `"01"`, …, `"99"`: the two decimal digits of every value below 100.
pub(crate) const DIGIT_PAIRS: [u8; 200] = {
    let mut table = [0_u8; 200];
    let mut value = 0;
    while value < 100 {
        table[2 * value] = b'0' + (value / 10) as u8;
        table[2 * value + 1] = b'0' + (value % 10) as u8;
        value += 1;
    }
    table
};

/// Delegates the entire integer formatting mini-language to its single owner.
pub fn format(rt: &mut Rt, value: Value, spec: Gc<Str>) -> PyResult<Value> {
    formatting::format_int(rt, value, spec)
}

/// Numeric hash modulo 2**61-1, with Python's reserved -1 remapped to -2.
#[inline]
pub fn hash(value: Value) -> i64 {
    if value.is_int_or_bool() {
        return crate::hashing::reserve(value.as_int());
    }
    let integer = storage(&value).expect("integer storage");
    if let Some(small) = integer.inline() {
        return small_hash(small);
    }
    hash_noninline(integer)
}

#[inline(never)]
fn hash_noninline(integer: &BigInt) -> i64 {
    if let Some((negative, words)) = integer.magnitude() {
        return hash_limbs(negative, words.iter().rev().copied());
    }
    let number = integer.wide().expect("wide integer");
    hash_limbs(number.sign() == Sign::Minus, number.iter_u64_digits().rev())
}

fn hash_limbs(negative: bool, digits: impl Iterator<Item = u64>) -> i64 {
    let hash = digits.fold(0, |hash, digit| {
        reduce_hash(u128::from(hash) << 64 | u128::from(digit))
    });
    signed_hash(negative, hash)
}

/// [`hash`] of an `i128`: the magnitude reduced modulo the Mersenne prime 2**61-1 by
/// folding (2**61 ≡ 1), then the sign.
const fn small_hash(value: i128) -> i64 {
    signed_hash(value < 0, reduce_hash(value.unsigned_abs()))
}

#[inline(always)]
const fn reduce_hash(magnitude: u128) -> u64 {
    const MASK: u64 = crate::hashing::MODULUS as u64;
    // Three base-2^61 digits fit in a u64 sum; folding that sum once leaves at
    // most MASK + 2. In particular MASK itself must reduce to zero.
    let sum = (magnitude as u64 & MASK)
        + ((magnitude >> 61) as u64 & MASK)
        + (magnitude >> 122) as u64;
    let folded = (sum & MASK) + (sum >> 61);
    if folded >= MASK { folded - MASK } else { folded }
}

#[inline(always)]
const fn signed_hash(negative: bool, hash: u64) -> i64 {
    crate::hashing::reserve(if negative { -(hash as i64) } else { hash as i64 })
}

/// Parses literal/test digits (optional sign, ASCII digits, radix 2..=36).
pub fn from_str_radix(rt: &mut Rt, digits: &str, radix: u32) -> PyResult<Value> {
    if !(2..=36).contains(&radix) {
        return Err(rt.raise(Exc::ValueError, "int() base must be >= 2 and <= 36, or 0"));
    }
    if radix.count_ones() != 1 {
        check_digit_limit(
            rt,
            digits.len() - usize::from(digits.starts_with(['-', '+'])),
            DigitDirection::Input,
        )?;
    }
    let Some(integer) = magnitude::parse_integer(digits.as_bytes(), radix) else {
        return Err(rt.raise(
            Exc::ValueError,
            format!("invalid literal for int() with base {radix}: {digits:?}"),
        ));
    };
    from_big(rt, integer)
}

#[derive(Clone, Copy)]
enum DigitDirection {
    Input,
    Output,
}

fn check_digit_limit(rt: &mut Rt, digits: usize, direction: DigitDirection) -> PyResult<()> {
    let limit = rt.shared.get_mut().int_max_str_digits;
    if limit != 0 && digits > limit {
        let message = match direction {
            DigitDirection::Input => format!(
                "Exceeds the limit ({limit} digits) for integer string conversion: value has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            ),
            DigitDirection::Output => format!(
                "Exceeds the limit ({limit} digits) for integer string conversion; use sys.set_int_max_str_digits() to increase the limit"
            ),
        };
        return Err(rt.raise(Exc::ValueError, message));
    }
    Ok(())
}

/// Parses Python integer text, including Unicode decimal digits and base autodetection.
pub fn parse(rt: &mut Rt, text: &[u32], base: u32) -> PyResult<Value> {
    if base != 0 && !(2..=36).contains(&base) {
        return Err(rt.raise(Exc::ValueError, "int() base must be >= 2 and <= 36, or 0"));
    }
    let original_base = base;
    let mut start = 0;
    let mut end = text.len();
    while start < end && numeric_space(text[start]) {
        start += 1;
    }
    while end > start && numeric_space(text[end - 1]) {
        end -= 1;
    }
    let mut text = &text[start..end];
    let negative = text.first() == Some(&u32::from(b'-'));
    if matches!(text.first(), Some(43 | 45)) {
        text = &text[1..];
    }
    let mut radix = base;
    let mut prefix = false;
    if text.len() >= 2 && unicode::decimal(text[0]) == Some(0) {
        let detected = match text[1] {
            98 | 66 => 2,
            111 | 79 => 8,
            120 | 88 => 16,
            _ => 0,
        };
        if detected != 0 && (base == 0 || base == detected) {
            radix = detected;
            prefix = true;
            text = &text[2..];
        }
    }
    if radix == 0 {
        radix = 10;
    }
    if prefix && text.first() == Some(&95) {
        text = &text[1..];
    }
    // Short texts keep their digits on the stack; longer ones on the heap.
    let mut inline = [0_u8; 64];
    let mut spilled = Vec::new();
    if text.len() > inline.len() {
        spilled.reserve(text.len());
    }
    let mut count = 0;
    let mut previous_digit = false;
    let mut invalid = text.is_empty();
    for &cp in text {
        if cp == 95 {
            if !previous_digit {
                invalid = true;
            }
            previous_digit = false;
            continue;
        }
        // ASCII letters are digits 10..36; Unicode decimal digits only exist outside ASCII
        // apart from 0-9.
        let digit = match cp {
            48..=57 => Some(cp - 48),
            65..=90 => Some(cp - 65 + 10),
            97..=122 => Some(cp - 97 + 10),
            0..=127 => None,
            _ => unicode::decimal(cp).map(u32::from),
        };
        match digit {
            Some(digit) if digit < radix => {
                let unit = if digit < 10 {
                    b'0' + digit as u8
                } else {
                    b'a' + digit as u8 - 10
                };
                if text.len() > inline.len() {
                    spilled.push(unit);
                } else {
                    inline[count] = unit;
                    count += 1;
                }
                previous_digit = true;
            }
            _ => {
                invalid = true;
                break;
            }
        }
    }
    if !previous_digit {
        invalid = true;
    }
    let digits: &[u8] = if text.len() > inline.len() {
        &spilled
    } else {
        &inline[..count]
    };
    if original_base == 0
        && !prefix
        && digits.first() == Some(&b'0')
        && digits.iter().any(|d| *d != b'0')
    {
        invalid = true;
    }
    if invalid {
        return Err(rt.raise(Exc::ValueError, "invalid literal for int()"));
    }
    if radix.count_ones() != 1 {
        check_digit_limit(rt, digits.len(), DigitDirection::Input)?;
    }
    if let Some(magnitude) = small_magnitude(digits, radix) {
        let value = if negative {
            0_i128.checked_sub_unsigned(magnitude)
        } else {
            i128::try_from(magnitude).ok()
        };
        if let Some(value) = value {
            return from_i128(rt, value);
        }
    }
    let Some(mut integer) = magnitude::parse_integer(digits, radix) else {
        return Err(rt.raise(Exc::ValueError, "invalid literal for int()"));
    };
    if negative {
        integer = -integer;
    }
    from_big(rt, integer)
}

/// The value of validated lower-case ASCII `digits` in `radix` when it fits `u128`: chunks
/// of 12 digits (36**12 < 2**63) accumulate in `u64`, with one 128-bit multiply-add each.
fn small_magnitude(digits: &[u8], radix: u32) -> Option<u128> {
    let mut value = 0_u128;
    for chunk in digits.chunks(12) {
        let mut part = 0_u64;
        for &unit in chunk {
            let digit = if unit <= b'9' {
                unit - b'0'
            } else {
                unit - b'a' + 10
            };
            part = part * u64::from(radix) + u64::from(digit);
        }
        let scale = u128::from(radix).pow(chunk.len() as u32);
        value = value.checked_mul(scale)?.checked_add(u128::from(part))?;
    }
    Some(value)
}

/// Correctly rounded conversion of any integer to binary64, raising on overflow.
pub fn to_f64(rt: &mut Rt, value: Value) -> PyResult<f64> {
    // `as` rounds an `i128` to nearest, ties to even, exactly as CPython does.
    if let Some(small) = operand_small(value) {
        return Ok(small as f64);
    }
    with_big(value, |integer| big_to_f64(rt, integer))
}

/// Converts a borrowed bigint to binary64, using the integer-conversion overflow message.
pub fn big_to_f64(rt: &mut Rt, integer: &Integer) -> PyResult<f64> {
    ratio_to_f64(rt, integer, &Integer::from(1)).map_err(|_| {
        rt.clear_exception();
        rt.raise(Exc::OverflowError, "int too large to convert to float")
    })
}

/// Correctly rounds an integer ratio to binary64, without separately rounding operands.
pub fn ratio_to_f64(rt: &mut Rt, numerator: &Integer, denominator: &Integer) -> PyResult<f64> {
    if denominator.sign() == Sign::NoSign {
        return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
    }
    let negative = (numerator.sign() == Sign::Minus) != (denominator.sign() == Sign::Minus);
    let n = numerator.magnitude();
    let d = denominator.magnitude();
    if n.bits() == 0 {
        return Ok(if negative { -0.0 } else { 0.0 });
    }
    let mut exponent = i128::from(n.bits()) - i128::from(d.bits());
    if exponent > 1024 {
        return Err(rt.raise(
            Exc::OverflowError,
            "integer division result too large for a float",
        ));
    }
    if exponent < -1075 {
        return Ok(if negative { -0.0 } else { 0.0 });
    }
    let order = if exponent >= 0 {
        n.cmp(&(d << exponent as usize))
    } else {
        (n << (-exponent) as usize).cmp(d)
    };
    if order == Ordering::Less {
        exponent -= 1;
    }
    let unit = (exponent - 52).max(-1074);
    let (scaled_n, scaled_d) = if unit < 0 {
        (n << (-unit) as usize, d.clone())
    } else {
        (n.clone(), d << unit as usize)
    };
    let mut quotient = &scaled_n / &scaled_d;
    let remainder = &scaled_n % &scaled_d;
    let halfway = (&remainder << 1_usize).cmp(&scaled_d);
    if halfway == Ordering::Greater || (halfway == Ordering::Equal && quotient.bit(0)) {
        quotient += 1_u32;
    }
    if exponent > 1023 {
        return Err(rt.raise(
            Exc::OverflowError,
            "integer division result too large for a float",
        ));
    }
    let q = quotient.iter_u64_digits().next().unwrap_or(0);
    let scale = if unit >= -1022 {
        f64::from_bits(((unit + 1023) as u64) << 52)
    } else {
        f64::from_bits(1_u64 << (unit + 1074) as u32)
    };
    let result = q as f64 * scale;
    if result.is_infinite() {
        return Err(rt.raise(
            Exc::OverflowError,
            "integer division result too large for a float",
        ));
    }
    Ok(if negative { -result } else { result })
}

/// Exact integral value represented by a finite binary64, truncated towards zero.
pub fn truncated_float(value: f64) -> Integer {
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exponent < 0 {
        return Integer::from(0);
    }
    let significand = (bits & ((1_u64 << 52) - 1)) | 1_u64 << 52;
    let integer = if exponent >= 52 {
        Integer::from(significand) << (exponent - 52) as usize
    } else {
        Integer::from(significand >> (52 - exponent))
    };
    if value.is_sign_negative() {
        -integer
    } else {
        integer
    }
}

/// Constructs an int subclass without breaking canonical exact-int representation.
pub fn subclass(rt: &mut Rt, ty: Gc<Type>, value: Value) -> PyResult<Value> {
    if ty == rt.ty(BuiltinType::Int) {
        to_exact(rt, value)
    } else if let Some(small) = small(value) {
        allocate_inline(rt, ty, small)
    } else {
        allocate_wide(rt, ty, to_big(value))
    }
}

#[cfg(test)]
mod hash_tests {
    use super::*;

    #[test]
    fn folds_all_three_hash_digits_and_reserves_negative_one() {
        let p = i128::from(crate::hashing::MODULUS);
        for multiple in [p, p * p, p << 64] {
            for delta in [-1, 0, 1] {
                let n = multiple + delta;
                let reduced = (n % p) as i64;
                assert_eq!(small_hash(n), reduced);
                assert_eq!(small_hash(-n), crate::hashing::reserve(-reduced));
            }
        }
        assert_eq!(small_hash(i128::MIN), -32);
    }
}
