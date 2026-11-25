//! Mutable native payloads report changed Rust-owned memory without a GC safepoint.

mod support;

use core::cell::RefCell;

use abi::Value;
use objects::native::{self, NativeObject};
use objects::{Exc, TypeFlags, typeops};

struct GrowingBuffer(RefCell<Vec<u8>>);
// SAFETY: the buffer has no GC edges, and its destructor only frees owned Rust memory.
unsafe impl NativeObject for GrowingBuffer {
    fn external_bytes(&self) -> usize {
        self.0.borrow().capacity()
    }
}
#[repr(align(64))]
struct Other(RefCell<Vec<u8>>);
// SAFETY: no GC edges; dropping only frees the owned Vec.
unsafe impl NativeObject for Other {
    fn external_bytes(&self) -> usize {
        self.0.borrow().capacity()
    }
}

#[test]
fn external_growth_and_shrinkage_are_reported_without_allocating_or_collecting() {
    let mut runtime = support::Runtime::new();
    let spec = typeops::StaticTypeSpec {
        name: "GrowingNativeBuffer",
        module: "tests",
        doc: None,
        layout: native::layout(1),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let result = typeops::new_static_type(&mut runtime, &spec, &[]);
    let ty = runtime.ok(result);
    let result = native::alloc(&mut runtime, ty, GrowingBuffer(RefCell::new(Vec::new())));
    let owner = runtime.ok(result);
    let payload = native::get::<GrowingBuffer>(&owner).expect("native buffer");
    // SAFETY: owner was allocated above with an initialized GrowingBuffer.
    assert!(core::ptr::eq(payload, unsafe { native::get_unchecked::<GrowingBuffer>(&owner) }));
    let baseline = runtime.heap().stats();

    payload.0.borrow_mut().resize(128 * 1024, 0);
    let capacity = payload.0.borrow().capacity();
    assert!(capacity >= 128 * 1024);
    // Updating an errored method's accounting must preserve its pending exception.
    let _ = runtime.raise(Exc::ValueError, "write failed after growing");
    assert!(native::sync_external::<GrowingBuffer>(&mut runtime, &owner));
    assert!(runtime.pending_matches(Exc::ValueError));
    assert_eq!(
        runtime.heap().stats().external_bytes,
        baseline.external_bytes + capacity
    );
    assert_eq!(runtime.heap().stats().collections, baseline.collections);
    assert_eq!(
        runtime.heap().stats().objects_allocated,
        baseline.objects_allocated
    );
    runtime.clear_exception();

    assert!(native::sync_external::<GrowingBuffer>(&mut runtime, &owner));
    assert_eq!(
        runtime.heap().stats().external_bytes,
        baseline.external_bytes + capacity
    );
    assert!(!native::sync_external::<Other>(&mut runtime, &owner));
    assert!(!native::sync_external::<GrowingBuffer>(
        &mut runtime,
        &Value::NONE
    ));
    assert_eq!(
        runtime.heap().stats().external_bytes,
        baseline.external_bytes + capacity
    );

    *payload.0.borrow_mut() = Vec::new();
    assert!(native::sync_external::<GrowingBuffer>(&mut runtime, &owner));
    assert_eq!(
        runtime.heap().stats().external_bytes,
        baseline.external_bytes
    );
    assert_eq!(runtime.heap().stats().collections, baseline.collections);
    assert_eq!(
        runtime.heap().stats().objects_allocated,
        baseline.objects_allocated
    );

    // SAFETY: Other owns bytes but has no GC edges, inline or otherwise.
    let result = unsafe { native::alloc_direct(&mut runtime, ty, Other(RefCell::new(vec![123; 11]))) };
    let aligned = runtime.ok(result);
    // SAFETY: the allocation above stored an initialized Other with its required alignment.
    let payload = unsafe { native::get_unchecked::<Other>(&aligned) };
    assert!(core::ptr::eq(payload, native::get::<Other>(&aligned).unwrap()));
    assert_eq!(core::ptr::from_ref(payload).addr() % 64, 0);
    assert_eq!(payload.0.borrow()[0], 123);
    let fields = runtime.fields(aligned).expect("native trailing slot");
    fields.set(&runtime, 0, owner);
    assert_eq!(fields.get(0), owner);
    let start = core::ptr::from_ref(payload).cast::<u8>();
    assert!(native::holder(&aligned, start, size_of::<Other>()).is_some());
    assert!(native::holder(&aligned, start.wrapping_add(size_of::<Other>()), 1).is_none());
    let before = runtime.heap().stats().external_bytes;
    let capacity = payload.0.borrow().capacity();
    *payload.0.borrow_mut() = Vec::new();
    assert!(native::sync_external::<Other>(&mut runtime, &aligned));
    assert_eq!(runtime.heap().stats().external_bytes, before - capacity);
    assert_eq!(fields.get(0), owner);
}
