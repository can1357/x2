//! Unit tests of the runtime-independent parts: element conversions, storage cells,
//! overlapping conversions, the fallible sort and the codecs' pure helpers.

use core::cmp::Ordering;

use super::codecs::{base64_variant, complete_prefix};
use super::element::{self, ElemKind, clamp_relative, parse_bigint64};
use super::typed_array::{copy_converted, default_order, merge_sort};
use super::{BackingCell, alloc_zeroed, realloc_storage};

#[test]
fn kinds_have_frozen_tags_widths_and_formats() {
    for (tag, kind) in ElemKind::ALL.iter().enumerate() {
        assert_eq!(*kind as usize, tag);
        assert_eq!(ElemKind::from_tag(tag as u8), Some(*kind));
    }
    assert_eq!(ElemKind::from_tag(12), None);
    assert_eq!(ElemKind::U8Clamped as u8, 2);
    assert_eq!(ElemKind::BigU64 as u8, 10);
    assert_eq!(ElemKind::F64.width(), 8);
    assert_eq!(ElemKind::F16.width(), 2);
    assert_eq!(ElemKind::I32.format(), "i");
    assert_eq!(ElemKind::BigU64.format(), "Q");
}

#[test]
fn number_stores_wrap_clamp_and_round() {
    let int = |kind, value| element::integer(kind, element::from_number(kind, value));
    assert_eq!(int(ElemKind::I8, 200.0), -56);
    assert_eq!(int(ElemKind::U8, -1.0), 255);
    assert_eq!(int(ElemKind::U8, 256.7), 0);
    assert_eq!(int(ElemKind::U32, 4_294_967_297.0), 1);
    assert_eq!(int(ElemKind::I32, f64::NAN), 0);
    assert_eq!(int(ElemKind::I16, f64::INFINITY), 0);
    assert_eq!(int(ElemKind::U8Clamped, 1.5), 2);
    assert_eq!(int(ElemKind::U8Clamped, 2.5), 2);
    assert_eq!(int(ElemKind::U8Clamped, -3.0), 0);
    assert_eq!(int(ElemKind::U8Clamped, 300.0), 255);
    assert_eq!(int(ElemKind::U8Clamped, f64::NAN), 0);
    assert_eq!(element::from_int(ElemKind::U8Clamped, -7), 0);
    assert_eq!(element::from_int(ElemKind::U8Clamped, 999), 255);
}

#[test]
fn float_stores_round_to_width() {
    let f32_bits = element::from_number(ElemKind::F32, 0.1);
    assert_eq!(element::number(ElemKind::F32, f32_bits), f64::from(0.1_f32));
    assert_eq!(element::from_number(ElemKind::F16, 1.0), 0x3C00);
    assert_eq!(element::from_number(ElemKind::F16, 65520.0), 0x7C00);
    assert_eq!(element::from_number(ElemKind::F16, -1.0e9), 0xFC00);
    assert!(element::number(ElemKind::F16, element::from_number(ElemKind::F16, f64::NAN)).is_nan());
}

#[test]
fn nan_payloads_box_canonically() {
    let payload = f64::from_bits(0x7FF0_0000_DEAD_BEEF);
    let boxed = element::float_value(payload);
    assert!(boxed.is_float());
    assert!(boxed.as_f64().is_nan());
    assert_eq!(boxed, element::float_value(f64::NAN));
    let negative = f64::from_bits(0xFFF8_0000_0000_1234);
    assert!(element::float_value(negative).is_float());
}

#[test]
fn conversions_between_kinds() {
    assert_eq!(element::convert(ElemKind::I8, ElemKind::U8Clamped, 0xFF), 0);
    assert_eq!(element::convert(ElemKind::U8, ElemKind::I8, 0xFF), 0xFF);
    assert_eq!(element::integer(ElemKind::I8, element::convert(ElemKind::U8, ElemKind::I8, 0xFF)), -1);
    assert_eq!(element::convert(ElemKind::F64, ElemKind::I32, 3.9_f64.to_bits()) as u32, 3);
    assert_eq!(element::convert(ElemKind::I16, ElemKind::F64, 0xFFFF), (-1.0_f64).to_bits());
    assert_eq!(element::convert(ElemKind::BigI64, ElemKind::BigU64, u64::MAX), u64::MAX);
    assert!(ElemKind::U32.copies_bits_from(ElemKind::I32));
    assert!(!ElemKind::U8Clamped.copies_bits_from(ElemKind::I8));
    assert!(!ElemKind::F32.copies_bits_from(ElemKind::U32));
}

#[test]
fn bigint_strings_parse_modulo_2_64() {
    assert_eq!(parse_bigint64("  42 "), Some(42));
    assert_eq!(parse_bigint64(""), Some(0));
    assert_eq!(parse_bigint64("-1"), Some(u64::MAX));
    assert_eq!(parse_bigint64("0x10"), Some(16));
    assert_eq!(parse_bigint64("18446744073709551617"), Some(1));
    assert_eq!(parse_bigint64("-0x1"), None);
    assert_eq!(parse_bigint64("1.5"), None);
    assert_eq!(parse_bigint64("0b"), None);
}

#[test]
fn relative_indices_clamp() {
    assert_eq!(clamp_relative(-2.0, 5), 3);
    assert_eq!(clamp_relative(-9.0, 5), 0);
    assert_eq!(clamp_relative(f64::NEG_INFINITY, 5), 0);
    assert_eq!(clamp_relative(7.0, 5), 5);
    assert_eq!(clamp_relative(f64::INFINITY, 5), 5);
    assert_eq!(clamp_relative(2.0, 5), 2);
}

#[test]
fn detached_cells_read_empty_and_free_once() {
    let cell = BackingCell::owning(alloc_zeroed(16).expect("allocation"), 16);
    assert_eq!(cell.byte_len(), 16);
    assert_eq!(cell.capacity(), 16);
    cell.detach();
    assert!(cell.is_detached());
    assert_eq!(cell.byte_len(), 0);
    assert_eq!(cell.capacity(), 0);
    assert!(cell.live_span().is_none());
    drop(cell);
}

#[test]
fn exported_cells_keep_storage_until_dropped() {
    let cell = BackingCell::owning(alloc_zeroed(4).expect("allocation"), 4);
    cell.exports.enter();
    let data = cell.data();
    cell.detach();
    // The export still owns the bytes: they stay allocated and writable.
    // SAFETY: the allocation is kept while the export is counted.
    unsafe { data.write(7) };
    assert_eq!(cell.capacity(), 4);
    cell.exports.leave();
    drop(cell);
}

#[test]
fn small_fixed_buffer_survives_relocation_before_publication_and_pinned_export() {
    use std::rc::Rc;
    let cell = super::new_cell(false, 21, None).expect("small cell");
    let moved = Rc::try_unwrap(cell).ok().expect("unique cell");
    let cell = Rc::new(moved);
    let lease = super::CellLease::acquire(Rc::clone(&cell));
    let published = super::CellRc::new(Rc::clone(&cell));
    let data = published.get().data.get();
    assert_eq!(data, cell.data());
    // SAFETY: 21 visible, initially zeroed bytes. The lease keeps the span
    // alive even if an external host detaches and no VM buffer remains.
    unsafe { assert_eq!(data.add(20).read(), 0); data.add(20).write(42); }
    cell.detach();
    drop(published);
    drop(cell);
    // SAFETY: `lease` is still live, so its exported byte 20 is readable.
    assert_eq!(unsafe { data.add(20).read() }, 42);
    drop(lease);
}

#[test]
fn reallocation_zeroes_growth() {
    let storage = alloc_zeroed(3).expect("allocation");
    // SAFETY: a fresh three-byte allocation.
    unsafe { storage.cast::<u8>().write_bytes(9, 3) };
    let grown = realloc_storage(storage, 8).expect("reallocation");
    // SAFETY: the reallocation holds eight initialised bytes.
    let bytes = unsafe { &*grown };
    assert_eq!(bytes, &[9, 9, 9, 0, 0, 0, 0, 0]);
    let shrunk = realloc_storage(grown, 0).expect("reallocation");
    super::free(shrunk);
}

#[test]
fn overlapping_conversions_read_the_source_first() {
    let mut bytes = [1_u8, 2, 3, 4, 0, 0, 0, 0, 0, 0];
    let base = bytes.as_mut_ptr();
    // Int8 elements at bytes 0..4 widened into Int16 elements at bytes 2..10.
    copy_converted(ElemKind::I8, base, ElemKind::I16, base.wrapping_add(2), 4);
    let widened: Vec<i16> = bytes[2..].chunks_exact(2).map(|pair| i16::from_ne_bytes([pair[0], pair[1]])).collect();
    assert_eq!(widened, [1, 2, 3, 4]);
    let mut same = [1_u8, 2, 3, 4, 5];
    let base = same.as_mut_ptr();
    copy_converted(ElemKind::U8, base, ElemKind::U8, base.wrapping_add(1), 4);
    assert_eq!(same, [1, 1, 2, 3, 4]);
}

#[test]
fn default_order_sorts_nan_last_and_negative_zero_first() {
    let mut bits: Vec<u64> = [f64::NAN, 1.0, -0.0, 0.0, -2.0].iter().map(|f| f.to_bits()).collect();
    bits.sort_by(|a, b| default_order(ElemKind::F64, *a, *b));
    let sorted: Vec<f64> = bits.iter().map(|&b| f64::from_bits(b)).collect();
    assert_eq!(sorted[0], -2.0);
    assert!(sorted[1] == 0.0 && sorted[1].is_sign_negative());
    assert!(sorted[2] == 0.0 && sorted[2].is_sign_positive());
    assert_eq!(sorted[3], 1.0);
    assert!(sorted[4].is_nan());
    assert_eq!(default_order(ElemKind::U32, 0xFFFF_FFFF, 1), Ordering::Greater);
    assert_eq!(default_order(ElemKind::I32, 0xFFFF_FFFF, 1), Ordering::Less);
}

#[test]
fn merge_sort_is_stable_and_survives_inconsistent_comparators() {
    let mut items: Vec<u64> = vec![5, 3, 9, 1, 3, 7];
    merge_sort(&mut items, |a, b| Ok(a as f64 - b as f64)).expect("no error");
    assert_eq!(items, [1, 3, 3, 5, 7, 9]);
    let mut chaos: Vec<u64> = (0..37).collect();
    let mut flip = false;
    merge_sort(&mut chaos, |_, _| {
        flip = !flip;
        Ok(if flip { 1.0 } else { f64::NAN })
    })
    .expect("no error");
    let mut seen = chaos.clone();
    seen.sort_unstable();
    assert_eq!(seen, (0..37).collect::<Vec<u64>>());
}

#[test]
fn codec_helpers() {
    assert_eq!(base64_variant(false, true).encode_to_string(b""), "");
    assert_eq!(base64_variant(false, true).encode_to_string(b"f"), "Zg==");
    assert_eq!(base64_variant(false, true).encode_to_string(b"fo"), "Zm8=");
    assert_eq!(base64_variant(false, true).encode_to_string(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64_variant(false, true).encode_to_string(&[0xFB, 0xFF]), "+/8=");
    assert_eq!(base64_variant(true, false).encode_to_string(&[0xFB, 0xFF]), "-_8");
    assert_eq!(complete_prefix(b"abc"), 3);
    assert_eq!(complete_prefix(&[b'a', 0xE2, 0x82]), 1);
    assert_eq!(complete_prefix(&[0xE2, 0x82, 0xAC]), 3);
    assert_eq!(complete_prefix(&[0xF0, 0x9F, 0x98]), 0);
    assert_eq!(complete_prefix(&[0xF0, 0x9F, 0x98, 0x80]), 4);
    assert_eq!(complete_prefix(&[0x80, 0x80]), 2);
}
