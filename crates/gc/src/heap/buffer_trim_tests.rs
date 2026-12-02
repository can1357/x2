//! Large buffers that grow in place ([`Heap::try_grow_buffer`]) and give back the pages past
//! what their owners still read ([`Tracer::buffer_extent`], a major collection's trim).

use core::ptr::{self, NonNull};

use abi::{GcHeader, ObjKind};

use crate::kind::KindOps;
use crate::test_fixture::{Fixture, scrub_stack, value};
use crate::trace::Tracer;

/// Kind of [`Span`] objects (unused by the shared fixture).
const SPAN: ObjKind = ObjKind::Set;

/// Reports an extent covering its whole buffer.
const WHOLE: usize = usize::MAX;

/// An owner of a heap buffer that reads its first `extent` bytes (or all of it).
#[repr(C)]
struct Span {
    header: GcHeader,
    buffer: *mut u8,
    extent: usize,
}

unsafe fn trace_span(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for `SPAN` objects only.
    let span = unsafe { object.cast::<Span>().as_ref() };
    tracer.buffer_extent(span.buffer, span.extent);
}

const unsafe fn size_span(_: NonNull<GcHeader>) -> usize {
    size_of::<Span>()
}

fn fixture() -> Fixture {
    let mut fixture = Fixture::small();
    fixture.heap.register_kind(
        SPAN,
        KindOps {
            trace: Some(trace_span),
            size: size_span,
            release: None,
        },
    );
    fixture
}

/// Rooted spans reading `extents` bytes of one new patterned buffer of `bytes` bytes: the
/// spans exist first, so the buffer is owned from the moment it exists.
fn spans(fixture: &mut Fixture, bytes: usize, extents: &[usize]) -> NonNull<u8> {
    let mut owners = Vec::new();
    for &extent in extents {
        let object = fixture.heap.alloc(SPAN, ptr::null_mut(), size_of::<Span>()).expect("span");
        let span = object.cast::<Span>().as_ptr();
        // SAFETY: the span was just allocated and nothing else refers to it.
        unsafe {
            (*span).buffer = ptr::null_mut();
            (*span).extent = extent;
        }
        fixture.roots().extra.push(value(object));
        owners.push(object);
    }
    let buffer = fixture.heap.alloc_growable_buffer(bytes).expect("buffer");
    for at in 0..bytes {
        // SAFETY: the buffer holds `bytes` bytes.
        unsafe { buffer.as_ptr().add(at).write(at as u8) };
    }
    for object in owners {
        // SAFETY: a rooted span, alive.
        unsafe { (*object.cast::<Span>().as_ptr()).buffer = buffer.as_ptr() };
        fixture.heap.barrier(object);
    }
    buffer
}

/// Whether the first `bytes` bytes of `buffer` still hold [`spans`]'s pattern.
fn intact(buffer: NonNull<u8>, bytes: usize) -> bool {
    // SAFETY: the caller's span keeps the buffer and at least `bytes` of it alive.
    (0..bytes).all(|at| unsafe { buffer.as_ptr().add(at).read() } == at as u8)
}

#[inline(never)]
fn collect(fixture: &mut Fixture) {
    scrub_stack();
    fixture.heap.collect();
}

#[test]
fn a_large_buffer_grows_in_place_and_a_small_one_does_not() {
    let mut fixture = fixture();
    let buffer = spans(&mut fixture, 512 << 10, &[WHOLE]);
    let mapped = fixture.heap.usage().large_bytes;
    // Below 1 MiB a reservation stops just under a huge page (`large::reservation`).
    assert!(fixture.heap.try_grow_buffer(buffer, 3 << 19), "a growable reservation holds 3x");
    assert!(fixture.heap.usage().large_bytes >= mapped + (1 << 20), "the new pages count as mapped");
    assert!(intact(buffer, 512 << 10));
    // SAFETY: the buffer now holds 1.5 MiB.
    unsafe { buffer.as_ptr().add((3 << 19) - 1).write(7) };
    assert!(!fixture.heap.try_grow_buffer(buffer, 64 << 20), "past the reservation it must move");
    let small = spans(&mut fixture, 256, &[WHOLE]);
    assert!(!fixture.heap.try_grow_buffer(small, 512 << 10), "small buffers never grow in place");
    collect(&mut fixture);
    assert!(intact(buffer, 512 << 10));
    assert_eq!(fixture.heap.verify(), Ok(()));
}

#[test]
fn a_major_gives_back_the_pages_past_the_longest_extent() {
    let mut fixture = fixture();
    let buffer = spans(&mut fixture, 4 << 20, &[100 << 10, 300 << 10]);
    let before = fixture.heap.usage().large_bytes;
    fixture.heap.collect_young();
    assert_eq!(fixture.heap.usage().large_bytes, before, "a minor trims nothing");
    collect(&mut fixture);
    let after = fixture.heap.usage().large_bytes;
    assert!(before - after >= 3 << 20, "kept {after} of {before} mapped bytes");
    assert!(intact(buffer, 300 << 10), "the longest extent survives");
    // Trimmed already: the next major finds nothing more to give back.
    collect(&mut fixture);
    assert_eq!(fixture.heap.usage().large_bytes, after);
    assert_eq!(fixture.heap.verify(), Ok(()));
}

#[test]
fn an_owner_reading_the_whole_buffer_keeps_its_pages() {
    let mut fixture = fixture();
    let buffer = spans(&mut fixture, 4 << 20, &[100 << 10, WHOLE]);
    let before = fixture.heap.usage().large_bytes;
    collect(&mut fixture);
    assert_eq!(fixture.heap.usage().large_bytes, before);
    assert!(intact(buffer, 4 << 20));
}

#[test]
fn an_extent_covering_the_buffer_keeps_its_pages() {
    let mut fixture = fixture();
    let buffer = spans(&mut fixture, 4 << 20, &[4 << 20]);
    let before = fixture.heap.usage().large_bytes;
    collect(&mut fixture);
    assert_eq!(fixture.heap.usage().large_bytes, before);
    assert!(intact(buffer, 4 << 20));
}

#[test]
fn an_abandoned_cycle_forgets_its_extents() {
    let mut fixture = fixture();
    spans(&mut fixture, 4 << 20, &[100 << 10]);
    fixture.heap.release_cursor_slots();
    scrub_stack();
    fixture.heap.start_major();
    while !fixture.heap.mark_slice(1) {}
    fixture.heap.abandon_major();
    assert!(fixture.heap.tracer.take_buffer_extents().is_empty());
}
