//! Conservative roots: the current thread's native stack and callee-saved registers.
//!
//! Rust helpers may keep `Value`s and object pointers in locals across allocations.
//! Every aligned word between the scanning frame and the thread's stack base is
//! therefore a candidate root, as is every callee-saved register, which may hold a
//! caller's value that no frame has spilled yet. Spilling those registers takes a few lines
//! of inline assembly per architecture (ADR 0001). The callee-saved set is the platform
//! ABI's: Windows x64 adds rdi, rsi and all 128 bits of xmm6-xmm15 to the System V set.

use core::arch::asm;
use core::hint::black_box;
use core::mem::MaybeUninit;
use core::ops::Range;
use core::ptr;

/// Words written by [`spill_and_scan`]'s register spill.
#[cfg(target_arch = "aarch64")]
pub const SPILL_WORDS: usize = 20;

/// Words written by [`spill_and_scan`]'s register spill.
#[cfg(all(target_arch = "x86_64", not(windows)))]
pub const SPILL_WORDS: usize = 6;

/// Words written by [`spill_and_scan`]'s register spill: eight general registers and ten
/// 128-bit vector registers.
#[cfg(all(target_arch = "x86_64", windows))]
pub const SPILL_WORDS: usize = 28;

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("the conservative stack scan supports only aarch64 and x86-64");

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("the conservative stack scan supports only macOS, Linux and Windows");

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentThreadStackLimits(low_limit: *mut usize, high_limit: *mut usize);
}

/// The calling thread's identity as the stack base cache keys it.
#[cfg(unix)]
type ThreadKey = libc::pthread_t;
/// The calling thread's identity as the stack base cache keys it.
#[cfg(windows)]
type ThreadKey = u32;

#[cfg(unix)]
fn current_thread() -> ThreadKey {
    // SAFETY: pthread_self has no preconditions.
    unsafe { libc::pthread_self() }
}

#[cfg(windows)]
fn current_thread() -> ThreadKey {
    // SAFETY: GetCurrentThreadId has no preconditions.
    unsafe { GetCurrentThreadId() }
}

/// The current thread's stack base (its highest address, exclusive), cached per thread
/// because Linux computes it from `/proc/self/maps` for the main thread.
#[derive(Default)]
pub struct StackBase {
    cached: Option<(ThreadKey, usize)>,
}

impl StackBase {
    /// Records `base` as the calling thread's stack base, so [`Self::get`] on this thread
    /// returns it without asking the system.
    pub fn set(&mut self, base: usize) {
        self.cached = Some((current_thread(), base));
    }

    /// The stack base of the calling thread.
    #[cfg(unix)]
    pub fn get(&mut self) -> usize {
        let thread = current_thread();
        match self.cached {
            Some((cached, base)) if cached == thread => base,
            _ => {
                let base = query_stack_range().1;
                self.cached = Some((thread, base));
                base
            }
        }
    }

    /// The stack base of the calling thread.
    ///
    /// Windows hands a finished thread's id to new threads at once, with a new stack, so the
    /// cached base counts only while it still bounds the calling thread's own stack. Asking
    /// costs two reads of the thread environment block.
    #[cfg(windows)]
    pub fn get(&mut self) -> usize {
        let thread = current_thread();
        let (low, high) = query_stack_range();
        match self.cached {
            Some((cached, base)) if cached == thread && base > low && base <= high => base,
            _ => {
                self.cached = Some((thread, high));
                high
            }
        }
    }
}

/// The calling thread's native stack base (its highest address, exclusive), asked from the
/// system; a thread records it once when it starts running Python.
pub fn current_stack_base() -> usize {
    query_stack_range().1
}

/// The calling thread's native stack limit (its lowest address), asked from the system: what a
/// thread x2 did not start can still use is the distance from its stack pointer to this.
pub fn current_stack_limit() -> usize {
    query_stack_range().0
}

/// The calling thread's stack as `(lowest address, highest address exclusive)`.
#[cfg(target_os = "macos")]
fn query_stack_range() -> (usize, usize) {
    // SAFETY: querying the calling thread's own stack has no preconditions.
    let (high, size) = unsafe {
        let this = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(this).addr(),
            libc::pthread_get_stacksize_np(this),
        )
    };
    (high - size, high)
}

/// The calling thread's stack as `(lowest address, highest address exclusive)`.
#[cfg(target_os = "linux")]
fn query_stack_range() -> (usize, usize) {
    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `attr` is valid for writes; on success it is initialised and destroyed below.
    let status = unsafe { libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) };
    assert_eq!(status, 0, "pthread_getattr_np failed");
    let mut low = ptr::null_mut();
    let mut size = 0;
    // SAFETY: `attr` was initialised above and the out-pointers are valid.
    let status = unsafe { libc::pthread_attr_getstack(attr.as_ptr(), &raw mut low, &raw mut size) };
    // SAFETY: `attr` was initialised above and is not used again.
    unsafe {
        libc::pthread_attr_destroy(attr.as_mut_ptr());
    }
    assert_eq!(status, 0, "pthread_attr_getstack failed");
    (low.addr(), low.addr() + size)
}

/// The calling thread's stack as `(lowest address, highest address exclusive)`: the whole
/// reservation, from its deallocation base to its base. The low end includes the guard
/// pages and the overflow guarantee, which the callers' native reserve has to cover.
#[cfg(windows)]
fn query_stack_range() -> (usize, usize) {
    let mut low = 0;
    let mut high = 0;
    // SAFETY: both out-pointers are valid for writes; the call reads the calling thread's
    // environment block and cannot fail.
    unsafe { GetCurrentThreadStackLimits(&raw mut low, &raw mut high) };
    (low, high)
}

/// Stores the callee-saved registers into `buffer`.
///
/// # Safety
/// `buffer` is valid for writing [`SPILL_WORDS`] words.
#[inline(always)]
unsafe fn spill(buffer: *mut usize) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: stores twenty words into `buffer`, which the caller guarantees has room for
    // exactly that, and touches no other memory, register or flag.
    unsafe {
        asm!(
            "stp x19, x20, [{buffer}]",
            "stp x21, x22, [{buffer}, #16]",
            "stp x23, x24, [{buffer}, #32]",
            "stp x25, x26, [{buffer}, #48]",
            "stp x27, x28, [{buffer}, #64]",
            "stp x29, x30, [{buffer}, #80]",
            "stp d8, d9, [{buffer}, #96]",
            "stp d10, d11, [{buffer}, #112]",
            "stp d12, d13, [{buffer}, #128]",
            "stp d14, d15, [{buffer}, #144]",
            buffer = in(reg) buffer,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    // SAFETY: stores six words into `buffer`, which the caller guarantees has room for
    // exactly that, and touches no other memory, register or flag.
    unsafe {
        asm!(
            "mov [{buffer}], rbx",
            "mov [{buffer} + 8], rbp",
            "mov [{buffer} + 16], r12",
            "mov [{buffer} + 24], r13",
            "mov [{buffer} + 32], r14",
            "mov [{buffer} + 40], r15",
            buffer = in(reg) buffer,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(all(target_arch = "x86_64", windows))]
    // SAFETY: stores twenty-eight words into `buffer`, which the caller guarantees has room
    // for exactly that, and touches no other memory, register or flag. The address sits in
    // rax, which is volatile, so no callee-saved register is overwritten before it is stored.
    // `movups` takes the 8-byte-aligned buffer; the whole 128 bits of xmm6-xmm15 are
    // callee-saved, so a vectorised pair of words may live there across calls.
    unsafe {
        asm!(
            "mov [rax], rbx",
            "mov [rax + 8], rbp",
            "mov [rax + 16], rdi",
            "mov [rax + 24], rsi",
            "mov [rax + 32], r12",
            "mov [rax + 40], r13",
            "mov [rax + 48], r14",
            "mov [rax + 56], r15",
            "movups [rax + 64], xmm6",
            "movups [rax + 80], xmm7",
            "movups [rax + 96], xmm8",
            "movups [rax + 112], xmm9",
            "movups [rax + 128], xmm10",
            "movups [rax + 144], xmm11",
            "movups [rax + 160], xmm12",
            "movups [rax + 176], xmm13",
            "movups [rax + 192], xmm14",
            "movups [rax + 208], xmm15",
            in("rax") buffer,
            options(nostack, preserves_flags),
        );
    }
}

/// A snapshot of the callee-saved registers, kept as a local of a long-lived native frame
/// so its address can serve as the floor of [`Heap::collect_with_native_floor`].
///
/// Values the frames above that local keep in callee-saved registers may be saved by the
/// prologues of deeper frames, below the floor, where the scan does not look. Capturing the
/// registers when the long-lived frame starts puts those values inside `[floor, stack base)`.
///
/// [`Heap::collect_with_native_floor`]: crate::Heap::collect_with_native_floor
#[repr(C)]
#[derive(Debug)]
pub struct NativeFloor {
    registers: [usize; SPILL_WORDS],
}

impl NativeFloor {
    /// Captures the callee-saved registers as the caller holds them.
    #[inline]
    pub fn capture() -> Self {
        let mut floor = MaybeUninit::<Self>::uninit();
        Self::capture_into(&mut floor);
        // SAFETY: `capture_into` initialized every word.
        unsafe { floor.assume_init() }
    }

    /// Spill directly into the driver frame. In particular, do not allocate and copy a
    /// register image in this helper's own frame on every callback.
    #[inline(never)]
    fn capture_into(out: &mut MaybeUninit<Self>) {
        // SAFETY: all SPILL_WORDS fit the output and `spill` writes them all on each ABI.
        unsafe { spill(out.as_mut_ptr().cast::<usize>()) };
    }

    /// The snapshot's own address: the floor to pass to
    /// [`Heap::collect_with_native_floor`](crate::Heap::collect_with_native_floor). Valid only
    /// while the snapshot stays where it is, as a local of the frame that captured it.
    pub const fn address(&self) -> *const u8 {
        (&raw const *self).cast()
    }
}

/// Where the current thread's native scan starts.
pub enum ScanStart {
    /// Spill the current registers, then scan the stack from the optional explicit floor.
    Current(Option<usize>),
    /// Use the registers saved at the mutator's entry to a collecting operation.
    Entry {
        registers: usize,
        floor: Option<usize>,
    },
}

/// Spills the callee-saved registers into a buffer in this frame, then calls
/// `visit(location, word)` for every aligned word from that buffer up to `base`, skipping
/// words stored inside `skip`. The first [`SPILL_WORDS`] locations are the registers.
///
/// With a `floor` that lies between the spill buffer and `base` (the address of a live
/// [`NativeFloor`] whose own [`SPILL_WORDS`] words already hold the callee-saved registers
/// of every frame at and above it), neither stack words nor current callee-saved registers
/// below `floor` are visited; any other `floor` is ignored.
///
/// Allocation slow paths and explicit collection APIs instead scan from their entry
/// snapshot; registers and frames of the allocator and collector are not mutator roots.
/// Never inlined, so a local spill buffer sits below every live frame of the caller.
#[inline(never)]
pub fn spill_and_scan(
    base: usize,
    start: ScanStart,
    skip: Range<usize>,
    visit: &mut impl FnMut(usize, usize),
) {
    let floor = match start {
        ScanStart::Current(floor) => floor,
        ScanStart::Entry { registers, floor } => {
            debug_assert!(registers < base && registers.is_multiple_of(size_of::<usize>()));
            scan_spill(registers, base, floor, skip, visit);
            return;
        }
    };
    let mut registers = MaybeUninit::<[usize; SPILL_WORDS]>::uninit();
    let buffer = registers.as_mut_ptr().cast::<usize>();
    // SAFETY: `buffer` has room for exactly `SPILL_WORDS` words.
    unsafe {
        spill(buffer);
    }
    scan_spill(buffer.addr(), base, floor, skip, visit);
    // Keeps the spilled registers alive, so their slots are not reused during the scan.
    black_box(&mut registers);
}

fn scan_spill(
    start: usize,
    base: usize,
    floor: Option<usize>,
    skip: Range<usize>,
    visit: &mut impl FnMut(usize, usize),
) {
    let spill_end = start + SPILL_WORDS * size_of::<usize>();
    let word_size = size_of::<usize>();
    match floor {
        Some(floor) if floor > spill_end && floor < base => {
            // `floor` is a live `NativeFloor::capture()` snapshot: its `SPILL_WORDS` words
            // already hold the callee-saved registers of every frame at and above `floor`.
            // Current registers below `floor` belong to returned `rust-preserve-none`
            // interpreter handlers or excluded native frames and must not pin dead values.
            let stack_start = floor.next_multiple_of(word_size);
            scan_words((stack_start..base).step_by(word_size), skip, visit);
        }
        _ => {
            scan_words((start..base).step_by(word_size), skip, visit);
        }
    }
}

#[inline(always)]
fn scan_words(
    words: impl Iterator<Item = usize>,
    skip: Range<usize>,
    visit: &mut impl FnMut(usize, usize),
) {
    for addr in words {
        if !skip.contains(&addr) {
            // SAFETY: these words are on this thread's live stack, mapped and word-aligned.
            // Conservative scanning has to read it whatever Rust types live there; the read is
            // volatile so it is never assumed to see a particular type.
            let word = unsafe { ptr::read_volatile(ptr::with_exposed_provenance::<usize>(addr)) };
            visit(addr, word);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::hint::black_box;
    use std::thread;

    use super::{NativeFloor, SPILL_WORDS, ScanStart, StackBase, spill_and_scan};

    #[test]
    fn scan_sees_locals_of_calling_frames_and_skips_the_skip_range() {
        let marker: usize = 0x5eed_0000_0000_1234;
        let marker = black_box(marker);
        let slot = black_box(&marker);
        let base = StackBase::default().get();
        let local = (&raw const marker).addr();
        assert!(local < base, "locals lie below the stack base");
        let mut seen = 0;
        spill_and_scan(base, ScanStart::Current(None), 0..0, &mut |_, word| {
            seen += usize::from(word == marker);
        });
        assert!(seen >= 1, "the marker local was not scanned");
        let mut skipped = 0;
        let skip = local..local + size_of::<usize>();
        spill_and_scan(base, ScanStart::Current(None), skip, &mut |_, word| {
            skipped += usize::from(word == marker);
        });
        assert!(skipped < seen, "the skip range was scanned");
        black_box(slot);
    }

    #[test]
    fn stack_base_is_stable_per_thread_and_differs_between_threads() {
        let mut base = StackBase::default();
        let here = base.get();
        assert_eq!(base.get(), here);
        let local = 0_u8;
        assert!((&raw const local).addr() < here);
        let other = thread::spawn(|| StackBase::default().get())
            .join()
            .expect("thread");
        assert_ne!(other, here);
    }

    /// Calls `inner` with the address of a local of this frame as the floor.
    #[inline(never)]
    fn middle(base: usize) -> (usize, usize) {
        let floor_local = black_box(0_usize);
        let floor = (&raw const floor_local).addr();
        let counts = inner(base, floor);
        black_box(&floor_local);
        counts
    }

    /// Scans with `floor` and counts visited words equal to a local of this frame, which
    /// lies below the floor (both stack and current registers), and to the outer marker.
    #[inline(never)]
    fn inner(base: usize, floor: usize) -> (usize, usize) {
        let marker = black_box(INNER_MARKER);
        let pinned = black_box(&marker);
        let mut counts = (0, 0);
        spill_and_scan(
            base,
            ScanStart::Current(Some(floor)),
            0..0,
            &mut |location, word| {
                assert!(
                    location >= floor,
                    "word at {location:#x}, below the floor {floor:#x}, was scanned"
                );
                counts.0 += usize::from(word == INNER_MARKER);
                counts.1 += usize::from(word == OUTER_MARKER);
            },
        );
        black_box(pinned);
        counts
    }

    const INNER_MARKER: usize = 0x5eed_0000_0000_4321;
    const OUTER_MARKER: usize = 0x5eed_0000_0000_8765;

    #[test]
    fn a_floor_hides_the_frames_below_it_but_not_those_above() {
        let outer = black_box(OUTER_MARKER);
        let pinned = black_box(&outer);
        let base = StackBase::default().get();
        let (inner_hits, outer_hits) = middle(base);
        assert_eq!(inner_hits, 0, "a stack word below the floor was scanned");
        assert!(outer_hits >= 1, "a stack word above the floor was skipped");
        black_box(pinned);
    }

    #[test]
    fn a_floor_outside_the_stack_is_ignored() {
        let marker: usize = black_box(0x5eed_0000_0000_9999);
        let pinned = black_box(&marker);
        let base = StackBase::default().get();
        for floor in [0, 8, base, base + 64, usize::MAX - 7] {
            let mut seen = 0;
            spill_and_scan(
                base,
                ScanStart::Current(Some(floor)),
                0..0,
                &mut |_, word| {
                    seen += usize::from(word == marker);
                },
            );
            assert!(seen >= 1, "floor {floor:#x} hid the stack");
        }
        black_box(pinned);
    }

    #[test]
    fn a_captured_floor_is_scanned_at_its_own_address() {
        let mut floor = NativeFloor::capture();
        floor.registers[SPILL_WORDS - 1] = INNER_MARKER;
        let address = floor.address().addr();
        assert_eq!(address, (&raw const floor).addr());
        let base = StackBase::default().get();
        let mut found = Vec::new();
        spill_and_scan(
            base,
            ScanStart::Current(Some(address)),
            0..0,
            &mut |location, word| {
                if word == INNER_MARKER && location >= address {
                    found.push(location);
                }
            },
        );
        let expected = address + (SPILL_WORDS - 1) * size_of::<usize>();
        assert!(
            found.contains(&expected),
            "the snapshot below the floor was skipped"
        );
        black_box(&floor);
    }
}
