//! Conservative roots in Emscripten's linear stack and Asyncify's saved Wasm locals.

use core::cell::Cell;
use core::ops::Range;
use core::ptr;

unsafe extern "C" {
    fn emscripten_stack_get_base() -> usize;
    fn emscripten_stack_get_end() -> usize;
    fn emscripten_stack_get_current() -> usize;
    fn emscripten_scan_registers(visit: unsafe extern "C" fn(usize, usize));
}

// Asyncify spills into a separate buffer, not the leading words of the linear stack scan.
#[cfg(debug_assertions)]
pub const SPILL_WORDS: usize = 0;

/// The current thread's linear-memory stack base.
#[derive(Default)]
pub struct StackBase(Option<usize>);

impl StackBase {
    pub const fn set(&mut self, base: usize) {
        self.0 = Some(base);
    }

    pub fn get(&mut self) -> usize {
        *self.0.get_or_insert_with(current_stack_base)
    }
}

/// Exclusive upper bound of the C stack in linear memory.
pub fn current_stack_base() -> usize {
    // SAFETY: querying the active stack has no preconditions.
    unsafe { emscripten_stack_get_base() }
}

/// Inclusive lower bound of the C stack in linear memory.
pub fn current_stack_limit() -> usize {
    // SAFETY: querying the active stack has no preconditions.
    unsafe { emscripten_stack_get_end() }
}

/// A C stack boundary; Wasm locals are captured later by Asyncify.
#[derive(Debug)]
pub struct NativeFloor(usize);

impl NativeFloor {
    /// Captures the bottom of the mutator frame that requests a collection.
    #[inline(always)]
    pub fn capture() -> Self {
        // SAFETY: querying the active stack pointer has no preconditions.
        Self(unsafe { emscripten_stack_get_current() })
    }

    /// The captured boundary in the active C stack.
    pub const fn address(&self) -> *const u8 {
        ptr::without_provenance(self.0)
    }
}

/// Selects the lowest C stack address to scan. Wasm locals have a separate scan.
pub enum ScanStart {
    Current(Option<usize>),
    Entry { registers: usize, floor: Option<usize> },
}

thread_local! {
    static ACTIVE_SCAN: Cell<*mut ()> = const { Cell::new(ptr::null_mut()) };
}

struct Scan<'a, F> {
    skip: Range<usize>,
    visit: &'a mut F,
}

impl<F: FnMut(usize, usize)> Scan<'_, F> {
    fn words(&mut self, start: usize, end: usize) {
        // Raw wasm32 pointers and addresses in NaN-boxed i64 Values both fit in the low
        // 32 bits. Check every four bytes, including i64 locals saved at 4-byte boundaries.
        let width = size_of::<usize>();
        let start = start.next_multiple_of(width);
        let end = end & !(width - 1);
        for addr in (start..end).step_by(width) {
            if !self.skip.contains(&addr) {
                // SAFETY: callers supply mapped, readable memory from an active stack.
                let word = unsafe { ptr::read_volatile(ptr::with_exposed_provenance(addr)) };
                (self.visit)(addr, word);
            }
        }
    }
}

/// Scans the active C stack, then asks Emscripten to spill the live Wasm locals for scanning.
pub fn spill_and_scan<F: FnMut(usize, usize)>(
    base: usize,
    start: ScanStart,
    skip: Range<usize>,
    visit: &mut F,
) {
    let mut scan = Scan { skip, visit };
    // SAFETY: querying the active stack pointer has no preconditions.
    let current = unsafe { emscripten_stack_get_current() };
    let (entry, floor) = match start {
        ScanStart::Current(floor) => (current, floor),
        ScanStart::Entry { registers, floor } => (registers, floor),
    };
    let start = [entry, floor.unwrap_or(current)]
        .into_iter()
        .filter(|addr| (current..base).contains(addr))
        .max()
        .unwrap_or(current);
    scan.words(start, base);

    ACTIVE_SCAN.with(|active| {
        assert!(active.get().is_null(), "reentrant Wasm root scan");
        active.set(ptr::from_mut(&mut scan).cast());
        // SAFETY: Asyncify suspends the caller without releasing its linear stack. It calls
        // `scan_locals` exactly once with the saved locals before resuming this call. Neither
        // the scanner nor the browser API can reenter the interpreter during this interval.
        unsafe { emscripten_scan_registers(scan_locals::<F>) };
        active.set(ptr::null_mut());
    });
}

unsafe extern "C" fn scan_locals<F: FnMut(usize, usize)>(start: usize, end: usize) {
    ACTIVE_SCAN.with(|active| {
        // SAFETY: registered by the suspended caller with exactly this callback's type. The
        // range passed by Emscripten covers the live part of the Asyncify save buffer.
        let scan = unsafe { &mut *active.get().cast::<Scan<'_, F>>() };
        scan.words(start, end);
    });
}
