//! Callback-free arm of `specialObjectsDequal` for exact builtin ArrayBuffers and typed
//! arrays. Bun reads their internal slots, not shadowable JS metadata properties. Use
//! only private backing memory, and only the live portion of a view. `None` requires
//! semantic comparison; in particular a strict typed array may need its expandos compared.

use abi::Value;
use objects::{Rt, dict};

use super::super::buffers::{self, ElemKind, JsArrayBuffer, JsTypedArray};

fn compare_buffers(a: &JsArrayBuffer, b: &JsArrayBuffer) -> Option<bool> {
    if a.is_shared() != b.is_shared() {
        return Some(false);
    }
    let a = a.private_comparison_cell()?;
    let b = b.private_comparison_cell()?;
    if a.is_detached() || b.is_detached() {
        return Some(false); // identity was handled by the caller
    }
    if a.byte_len() != b.byte_len() {
        return Some(false);
    }
    // SAFETY: the checked cells own these live byte spans; no callbacks, exports or
    // shared storage can alter them while the two slices are being compared.
    Some(unsafe {
        core::slice::from_raw_parts(a.data(), a.byte_len()) == core::slice::from_raw_parts(b.data(), b.byte_len())
    })
}

/// The spans have the same length, a multiple of the width of their common element kind.
fn float_elements_equal<const N: usize>(a: &[u8], b: &[u8], equal: impl Fn([u8; N], [u8; N]) -> bool) -> bool {
    a.as_chunks::<N>().0.iter().zip(b.as_chunks::<N>().0).all(|(&left, &right)| equal(left, right))
}

fn compare_views(rt: &Rt, a: Value, b: Value, x: &JsTypedArray, y: &JsTypedArray, strict: bool) -> Option<bool> {
    let kind = x.kind();
    let class = super::super::type_rt(rt, &buffers::JS_TYPED_ARRAY_KINDS[kind as usize])?;
    if rt.type_of(a) != class {
        return None;
    }
    if kind != y.kind() {
        return buffers::is_builtin_instance(rt, b, y).then_some(false);
    }
    // One registry lookup suffices for two views of the same element kind.
    if rt.type_of(b) != class {
        return None;
    }
    let (left, len) = x.private_comparison_span()?;
    let (right, other_len) = y.private_comparison_span()?;
    if len != other_len {
        return Some(false);
    }
    // SAFETY: private_comparison_span includes the live offset and length and the backing cells are
    // private and unexported. The reads below run no guest code and may overlap.
    let (left, right) = unsafe { (core::slice::from_raw_parts(left, len), core::slice::from_raw_parts(right, len)) };
    if strict || !kind.is_float() {
        if left != right {
            return Some(false);
        }
        // Strict typed arrays whose contents match still compare extra own keys, even
        // symbols. The semantic `hasExtraOwnProperties` recognizes only uint32 indices.
        if strict && (x.expandos().is_some_and(|d| dict::len(d) != 0)
            || y.expandos().is_some_and(|d| dict::len(d) != 0)
            || (len >> kind.shift()) as u64 > (1_u64 << 32))
        {
            return None;
        }
        return Some(true);
    }
    // Loose equality uses JS !== on the numbers: NaNs never compare equal, +/-0 do.
    Some(match kind {
        ElemKind::F16 => float_elements_equal(left, right, |a, b| {
            let a = u16::from_ne_bytes(a);
            let b = u16::from_ne_bytes(b);
            (a == b && a & 0x7fff <= 0x7c00) || (a | b) & 0x7fff == 0
        }),
        ElemKind::F32 => float_elements_equal(left, right, |a, b| f32::from_ne_bytes(a) == f32::from_ne_bytes(b)),
        ElemKind::F64 => float_elements_equal(left, right, |a, b| f64::from_ne_bytes(a) == f64::from_ne_bytes(b)),
        _ => unreachable!("float element kind"),
    })
}

pub(super) fn compare(rt: &Rt, a: Value, b: Value, strict: bool) -> Option<bool> {
    if let Some(x) = buffers::typed_array(&a) {
        return compare_views(rt, a, b, x, buffers::typed_array(&b)?, strict);
    }
    let x = buffers::builtin_array_buffer(rt, &a)?;
    let y = buffers::builtin_array_buffer(rt, &b)?;
    compare_buffers(x, y)
}
