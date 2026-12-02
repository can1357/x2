//! HTML text escaping without transcoding or rebuilding strings that have no metacharacters.

use abi::{Value, rooted};
use objects::layout::copy_bytes;
use objects::string::{self, Str};
use objects::{Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt};

use super::ops_helpers::bun_to_string;
use super::{arg, range_error};

/// Bun's public `escapeHTML` function, exported from `internal:runtime`.
pub(super) const METHOD: MethodDef = MethodDef::method("escapeHTML", NativeFn::Positional {
    min: 0,
    max: NativeFn::VARARGS,
    f: escape_html,
})
.as_intrinsic(Intrinsic::EscapeHtml)
.with_js_length(2);

fn escape_html(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = bun_to_string(rt, arg(args, 0))?;
    escape_html_string(rt, Gc::<Str>::exact(text).expect("ToString returns a str"))
}

/// Bun's HTML escaper after `ToString`; the original string is returned on a clean scan.
#[inline]
pub fn escape_html_string(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    if let Some(units) = string::narrow_units(&text) {
        escape::<_, 16>(rt, text, units)
    } else if let Some(units) = string::ucs2_units(&text) {
        escape::<_, 8>(rt, text, units)
    } else {
        escape::<_, 4>(rt, text, string::ucs4_units(&text).expect("wide str"))
    }
}

#[inline(always)]
const fn entity(point: u32) -> &'static [u8] {
    match point {
        0x22 => b"&quot;",
        0x26 => b"&amp;",
        0x27 => b"&#x27;",
        0x3c => b"&lt;",
        0x3e => b"&gt;",
        _ => b"",
    }
}

#[inline(always)]
fn escape<T: Copy + From<u8> + Into<u32>, const N: usize>(rt: &mut Rt, text: Gc<Str>, input: &[T]) -> PyResult<Value> {
    let mut matched = Matches::<T, N>::new(input);
    let Some(first) = matched.next() else { return Ok(text.value(rt)) };
    expand::<T, N>(rt, text, input, first, matched)
}

#[inline(never)]
fn expand<T: Copy + From<u8> + Into<u32>, const N: usize>(
    rt: &mut Rt,
    text: Gc<Str>,
    input: &[T],
    first: usize,
    matched: Matches<'_, T, N>,
) -> PyResult<Value> {
    let initial = input.len() + extra(input[first].into());
    let length = matched.clone().size(initial)
        .ok_or_else(|| range_error(rt, "Invalid string length"))?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, text.value(rt));
        // SAFETY: the source is rooted across allocation. This replaces ASCII with ASCII
        // and retains every other code point, so the width and ASCII flag stay canonical.
        unsafe {
            string::from_same_width_fill(rt, text, length, |out| {
                let mut out = out.cast::<T>();
                let mut start = 0;
                for at in core::iter::once(first).chain(matched) {
                    let clean = at - start;
                    copy_bytes(input.as_ptr().add(start).cast(), out.cast(), clean * size_of::<T>());
                    out = write_entity(out.add(clean), input.as_ptr().add(at).read().into());
                    start = at + 1;
                }
                copy_bytes(input.as_ptr().add(start).cast(), out.cast(), (input.len() - start) * size_of::<T>());
            })
        }
    })
}

#[inline(always)]
const fn extra(point: u32) -> usize {
    entity(point).len().saturating_sub(1)
}

/// The replacement in the low six bytes and its length above them.
const PACKED_ENTITIES: [u64; 64] = {
    let mut table = [0; 64];
    let mut point = 0;
    while point < table.len() {
        let entity = entity(point as u32);
        let mut bytes = [0; 8];
        let mut i = 0;
        while i < entity.len() {
            bytes[i] = entity[i];
            i += 1;
        }
        bytes[6] = i as u8;
        table[point] = u64::from_le_bytes(bytes);
        point += 1;
    }
    table
};

/// # Safety
/// `T` is `u8`, `u16` or `u32`; `point` is a metacharacter and `out` has room for its entity.
#[inline(always)]
unsafe fn write_entity<T: From<u8>>(mut out: *mut T, point: u32) -> *mut T {
    // SAFETY: the caller checked the metacharacter and reserved the full entity.
    unsafe {
        if size_of::<T>() == 1 {
            let packed = *PACKED_ENTITIES.get_unchecked(point as usize);
            let len = (packed >> 48) as usize;
            let rest = len - 4;
            out.cast::<u32>().write_unaligned((packed as u32).to_le());
            out.add(rest).cast::<u32>().write_unaligned(((packed >> (rest * 8)) as u32).to_le());
            out.add(len)
        } else {
            for &byte in entity(point) {
                out.write(T::from(byte));
                out = out.add(1);
            }
            out
        }
    }
}

#[derive(Clone)]
struct Matches<'a, T, const N: usize> {
    input: &'a [T],
    /// Start of the next nominal vector or scalar tail.
    cursor: usize,
    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    mask: u64,
}

impl<'a, T, const N: usize> Matches<'a, T, N> {
    #[inline(always)]
    const fn new(input: &'a [T]) -> Self {
        Self {
            input,
            cursor: 0,
            #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
            mask: 0,
        }
    }
}

impl<T: Copy + Into<u32>, const N: usize> Matches<'_, T, N> {
    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    // NEON reports a nibble per unit; SSE2 gives a bit per byte.
    const STRIDE: usize = if cfg!(target_arch = "aarch64") { 4 } else { size_of::<T>() };

    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    #[inline(always)]
    fn next_vector(&mut self) -> bool {
        let Some(tail) = self.input.get(self.cursor..) else { return false };
        if let Some(chunk) = tail.first_chunk::<N>() {
            self.mask = vector::mask(chunk);
        } else if !tail.is_empty() && let Some(chunk) = self.input.last_chunk::<N>() {
            // The final load overlaps the preceding vector; discard its already-scanned lanes.
            self.mask = vector::mask(chunk) >> ((N - tail.len()) * Self::STRIDE);
        } else {
            return false;
        }
        self.cursor += N;
        true
    }

    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    #[inline(always)]
    fn seek_vector(&mut self) {
        let (chunks, _) = self.input.as_chunks::<N>();
        let Some(chunks) = chunks.get(self.cursor / N..) else { return };
        for (skip, chunk) in chunks.iter().enumerate() {
            let mask = vector::mask(chunk);
            if mask != 0 {
                self.cursor += (skip + 1) * N;
                self.mask = mask;
                return;
            }
        }
        self.cursor += chunks.len() * N;
        self.next_vector();
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    #[inline(always)]
    fn size(mut self, mut length: usize) -> Option<usize> {
        loop {
            // Add each byte's nibbles, then sum the eight bytes.
            const LOW: u64 = 0x0f0f_0f0f_0f0f_0f0f;
            let pairs = (self.mask & LOW) + ((self.mask >> 4) & LOW);
            let added = pairs.wrapping_mul(0x0101_0101_0101_0101) >> 56;
            length = length.checked_add(added as usize)?;
            if !self.next_vector() {
                break;
            }
        }
        if let Some(tail) = self.input.get(self.cursor..) {
            length = tail.iter().try_fold(length, |n, &point| n.checked_add(extra(point.into())))?;
        }
        Some(length)
    }

    #[cfg(not(all(target_arch = "aarch64", target_endian = "little")))]
    #[inline(always)]
    fn size(mut self, length: usize) -> Option<usize> {
        let input = self.input;
        self.try_fold(length, |n, at| n.checked_add(extra(input[at].into())))
    }
}

impl<T: Copy + Into<u32>, const N: usize> Iterator for Matches<'_, T, N> {
    type Item = usize;

    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
        {
            if self.mask == 0 {
                self.seek_vector();
            }
            if self.mask != 0 {
                let stride = Self::STRIDE;
                let lane = self.mask.trailing_zeros() as usize / stride;
                self.mask &= !(((1_u64 << stride) - 1) << (lane * stride));
                return Some(self.cursor - N + lane);
            }
        }
        let at = self.input.get(self.cursor..)?.iter().position(|&point| extra(point.into()) != 0)?;
        self.cursor += at + 1;
        Some(self.cursor - 1)
    }
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
mod vector {
    #[cfg(target_arch = "aarch64")]
    use core::arch::aarch64::{
        uint8x16x2_t, vcombine_u8, vcombine_u16, vdup_n_u8, vdup_n_u16, vdupq_n_u8, vget_lane_u64,
        vld1q_u8, vqmovn_u16, vqmovn_u32, vqtbl2q_u8, vreinterpret_u64_u8, vreinterpretq_u16_u8,
        vreinterpretq_u32_u8, vshrn_n_u16, vsubq_u8,
    };
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_cmpeq_epi16, _mm_cmpeq_epi32, _mm_loadu_si128, _mm_movemask_epi8,
        _mm_or_si128, _mm_set1_epi8, _mm_set1_epi16, _mm_set1_epi32,
    };

    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    pub(super) fn mask<T, const N: usize>(chunk: &[T; N]) -> u64 {
        const { assert!(size_of::<[T; N]>() == 16) };
        const TABLE: [u8; 32] = {
            let mut table = [0; 32];
            let mut i = 0;
            while i < table.len() {
                table[i] = super::extra((i + b'"' as usize) as u32) as u8 * 0x11;
                i += 1;
            }
            table
        };
        // SAFETY: NEON is a baseline feature. Both unaligned loads read complete
        // 16-byte vectors from the input or from the byte table.
        unsafe {
            let data = vld1q_u8(chunk.as_ptr().cast());
            let bytes = match size_of::<T>() {
                1 => data,
                2 => vcombine_u8(vqmovn_u16(vreinterpretq_u16_u8(data)), vdup_n_u8(255)),
                _ => vcombine_u8(
                    vqmovn_u16(vcombine_u16(vqmovn_u32(vreinterpretq_u32_u8(data)), vdup_n_u16(255))),
                    vdup_n_u8(255),
                ),
            };
            // Non-Latin-1 units saturate to 255. A TBL index outside the range
            // starting at '"' is zero, so neither they nor any padding match.
            // Repeating the expansion length in each nibble packs it into four bits per unit.
            let table = uint8x16x2_t(vld1q_u8(TABLE.as_ptr()), vld1q_u8(TABLE.as_ptr().add(16)));
            let hits = vqtbl2q_u8(table, vsubq_u8(bytes, vdupq_n_u8(b'"')));
            vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(hits))))
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    pub(super) fn mask<T, const N: usize>(chunk: &[T; N]) -> u64 {
        const { assert!(size_of::<[T; N]>() == 16) };
        // SAFETY: SSE2 is a baseline feature; the unaligned load reads all 16 bytes of `chunk`.
        unsafe {
            let data = _mm_loadu_si128(chunk.as_ptr().cast());
            let splat = |byte: u8| match size_of::<T>() {
                1 => _mm_set1_epi8(byte.cast_signed()),
                2 => _mm_set1_epi16(i16::from(byte)),
                _ => _mm_set1_epi32(i32::from(byte)),
            };
            let eq = |a, b| match size_of::<T>() {
                1 => _mm_cmpeq_epi8(a, b),
                2 => _mm_cmpeq_epi16(a, b),
                _ => _mm_cmpeq_epi32(a, b),
            };
            // `&` and `'` differ only in bit 0; `<` and `>` only in bit 1.
            let a = eq(_mm_or_si128(data, splat(1)), splat(b'\''));
            let b = eq(_mm_or_si128(data, splat(2)), splat(b'>'));
            let hits = _mm_or_si128(eq(data, splat(b'"')), _mm_or_si128(a, b));
            _mm_movemask_epi8(hits) as u64
        }
    }
}
