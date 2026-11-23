//! Includes first use: lazily installed decoder tables must not hide a heap allocation.

mod support;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use core::hint::black_box;
use std::alloc::System;

use isa::{arm64, x64};

thread_local! { static CALLS: Cell<usize> = const { Cell::new(0) }; }

struct Count;
#[global_allocator]
static ALLOC: Count = Count;

// SAFETY: allocation and deallocation are forwarded with the original layouts. The counter
// is thread-local and has a const initializer; updating it never allocates.
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.update(|n| n + 1);
        // SAFETY: GlobalAlloc caller's layout.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: allocated by System with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn encode_and_decode_without_allocating() {
    let a = support::corpus("arm64");
    let x = support::corpus("x64");
    let before = CALLS.get();
    let mut buf = [0; 16];
    let mut e = arm64::Emitter::new(&mut buf, 0);
    e.put(arm64::encode!(simd_dp::asimdperm, ZIP1_asimdperm_only(1, 0, 2, 1, 0)).unwrap());
    e.assemble(
        arm64::Code::B_only_branch_imm,
        0,
        &[arm64::Operand::label(0)],
    )
    .unwrap();
    black_box(e.code());
    let mut e = x64::Emitter::new(&mut buf, 0);
    x64::forms::add_rm64_r64(
        &mut e,
        x64::RegMem::Mem(x64::Mem::base(x64::Gpr::R12, 8)),
        x64::Gpr::R9,
    );
    black_box(e.code());
    for (i, &word) in a.as_chunks::<4>().0.iter().enumerate() {
        let d = arm64::decode(u32::from_le_bytes(word), i as u64 * 4);
        black_box((d.text.as_str(), d.target));
    }
    let mut at = 0;
    while at < x.len() {
        let d = x64::decode(&x[at..], at as u64);
        black_box((d.text.as_str(), d.target));
        at += d.len;
    }
    black_box(arm64::decode(u32::MAX, 0));
    black_box(x64::decode(&[0x0f], 0));
    assert_eq!(CALLS.get() - before, 0);
}
