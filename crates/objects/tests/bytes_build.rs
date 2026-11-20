//! In-place immutable bytes construction.

mod support;

use core::cell::Cell;
use objects::{Exc, bytes, hashing};

#[test]
fn builds_zeroed_bytes_and_reuses_singletons() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let empty = bytes::from_fn(rt, 0, |data| assert!(data.is_empty())).expect("empty");
    assert_eq!(empty, rt.shared().consts.empty_bytes);
    let one = bytes::from_fn(rt, 1, |data| {
        assert_eq!(data, &[0]);
        data[0] = 255;
    })
    .expect("one byte");
    assert_eq!(one, rt.shared().consts.single_bytes[255]);
    let value = bytes::from_fn(rt, 4, |data| {
        assert_eq!(data, &[0, 0, 0, 0]);
        data[1] = 65;
    })
    .expect("filled bytes");
    assert_eq!(bytes::as_vec(value), Some(vec![0, 65, 0, 0]));
    let expected = bytes::from_bytes(rt, &[0, 65, 0, 0]).expect("comparison");
    let hash = hashing::hash(rt, value).expect("hash");
    assert_eq!(hash, hashing::hash(rt, expected).expect("same hash"));
}

#[test]
fn impossible_size_raises_before_calling_fill() {
    let mut runtime = support::Runtime::new();
    let called = Cell::new(false);
    let result = bytes::from_fn(&mut runtime, usize::MAX, |_| called.set(true));
    assert!(!called.get());
    runtime.expect_err(result, Exc::MemoryError);
}
