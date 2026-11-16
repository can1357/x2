//! Register allocation: a fixed prefix plus a stack-like temporary watermark.
//!
//! Locals, cells and hidden slots occupy `0 .. fixed`, as the symbol table and the unit
//! layout assign them. Temporaries are allocated at the watermark `top` and released in
//! LIFO order; `framesize` is the high-water mark. A call window reserves its frame header
//! at the watermark, so no live temporary can sit at or above `B - 4` (PLAN §2.5 F2).

use crate::operand::Reg;

/// Slots of a call frame header below the first argument: `B-4 .. B`.
const HEADER: u32 = 4;

/// The register state of one unit.
#[derive(Clone, Debug)]
pub struct Registers {
    fixed: u32,
    top: u32,
    high: u32,
}

/// A call frame being staged: header at `B-4 .. B`, callee at `B-2`, arguments from `B`.
#[must_use = "a call window must be closed"]
#[derive(Debug, PartialEq, Eq)]
pub struct CallWindow {
    base: Reg,
    args: u32,
    method: bool,
}

impl CallWindow {
    /// `B`: the first argument slot and the call instruction's B operand.
    pub const fn base(&self) -> Reg {
        self.base
    }

    /// `B-2`: where the callee goes (and `LOAD_METHOD`'s destination).
    pub const fn callee(&self) -> Reg {
        Reg::new(self.base.index() - 2)
    }

    /// Argument slots reserved so far, the receiver of a method call included.
    pub const fn args(&self) -> u32 {
        self.args
    }

    /// Whether `LOAD_METHOD` staged the callee, so the call is a `CALL_METHOD`.
    pub const fn is_method(&self) -> bool {
        self.method
    }

    /// Records that `LOAD_METHOD` staged the callee and the receiver-or-`NoSelf` slot.
    pub const fn set_method(&mut self) {
        self.method = true;
    }
}

impl Registers {
    /// Temporaries start at `fixed`.
    pub const fn new(fixed: u32) -> Self {
        Self {
            fixed,
            top: fixed,
            high: fixed,
        }
    }

    /// The watermark: the next slot `alloc` returns.
    pub const fn top(&self) -> Reg {
        Reg::new(self.top)
    }

    /// Whether `reg` is a temporary rather than a fixed slot.
    pub const fn is_temp(&self, reg: Reg) -> bool {
        reg.index() >= self.fixed
    }

    /// The high-water mark: the frame size so far.
    pub const fn framesize(&self) -> u32 {
        self.high
    }

    /// Reserves `n` consecutive temporaries and returns the first.
    pub fn reserve(&mut self, n: u32) -> Reg {
        let first = self.top;
        self.top = self.top.checked_add(n).expect("register count fits u32");
        self.high = self.high.max(self.top);
        Reg::new(first)
    }

    /// Reserves one temporary.
    pub fn alloc(&mut self) -> Reg {
        self.reserve(1)
    }

    /// Releases temporary `reg`, which must be the most recently allocated one.
    ///
    /// Fixed slots are not released.
    pub fn free(&mut self, reg: Reg) {
        if self.is_temp(reg) {
            assert_eq!(
                reg.index() + 1,
                self.top,
                "temporaries are released in LIFO order"
            );
            self.top -= 1;
        }
    }

    /// Releases every temporary at or above `mark`, a watermark saved with [`Registers::top`].
    pub fn release_to(&mut self, mark: Reg) {
        assert!(
            self.fixed <= mark.index() && mark.index() <= self.top,
            "watermark {} outside {}..={}",
            mark.index(),
            self.fixed,
            self.top
        );
        self.top = mark.index();
    }

    /// Opens a call window at the watermark: reserves the four header slots `B-4 .. B`.
    pub fn open_call(&mut self) -> CallWindow {
        let header = self.reserve(HEADER);
        CallWindow {
            base: header.offset(HEADER),
            args: 0,
            method: false,
        }
    }

    /// Reserves the next argument slot of `window`.
    ///
    /// Everything evaluated for earlier arguments must have been released.
    pub fn call_arg(&mut self, window: &mut CallWindow) -> Reg {
        assert_eq!(
            self.top,
            window.base.index() + window.args,
            "a temporary is live inside the call window"
        );
        window.args += 1;
        self.alloc()
    }

    /// Collapses the arguments staged in `window` into one slot, `B`, which now holds the
    /// positional pack built from them (`BUILD_LIST B, B, #n`, emitted by the caller first).
    ///
    /// Requires at least one staged argument, nothing else live in the window, and a window
    /// that is not a method call.
    pub fn collapse_args(&mut self, window: &mut CallWindow) {
        assert!(!window.method, "a method call cannot become a CALL_EX");
        assert!(window.args >= 1, "there is no staged argument to collapse");
        assert_eq!(
            self.top,
            window.base.index() + window.args,
            "a temporary is live inside the call window"
        );
        self.release_to(window.base.offset(1));
        window.args = 1;
    }

    /// Closes `window` once its call is emitted, releasing the header and the arguments.
    pub fn close_call(&mut self, window: CallWindow) {
        assert_eq!(
            self.top,
            window.base.index() + window.args,
            "a temporary is live inside the call window"
        );
        self.release_to(Reg::new(window.base.index() - HEADER));
    }
}

#[cfg(test)]
mod tests {
    use super::Registers;
    use crate::operand::Reg;

    #[test]
    fn watermark_is_lifo_with_a_high_water_mark() {
        let mut regs = Registers::new(3);
        assert_eq!(regs.top(), Reg::new(3));
        let a = regs.alloc();
        let b = regs.alloc();
        assert_eq!((a, b), (Reg::new(3), Reg::new(4)));
        assert!(regs.is_temp(a) && !regs.is_temp(Reg::new(2)));
        regs.free(Reg::new(1));
        regs.free(b);
        regs.free(a);
        assert_eq!(regs.top(), Reg::new(3));
        let block = regs.reserve(5);
        assert_eq!(block, Reg::new(3));
        regs.release_to(Reg::new(4));
        assert_eq!(regs.top(), Reg::new(4));
        regs.release_to(Reg::new(3));
        assert_eq!(regs.framesize(), 8);
    }

    #[test]
    #[should_panic(expected = "LIFO")]
    fn out_of_order_release_panics() {
        let mut regs = Registers::new(0);
        let a = regs.alloc();
        let _b = regs.alloc();
        regs.free(a);
    }

    #[test]
    fn call_windows_leave_the_header_free_and_nest() {
        let mut regs = Registers::new(2);
        let live = regs.alloc();
        let mut outer = regs.open_call();
        assert_eq!(outer.base(), Reg::new(7));
        assert_eq!(outer.callee(), Reg::new(5));
        assert!(
            live.index() < outer.base().index() - 4,
            "no live temporary at or above B-4"
        );
        let first = regs.call_arg(&mut outer);
        assert_eq!(first, outer.base());
        let second = regs.call_arg(&mut outer);
        assert_eq!(second, Reg::new(8));
        let mut inner = regs.open_call();
        assert_eq!(inner.base(), Reg::new(13));
        assert_eq!(regs.call_arg(&mut inner), Reg::new(13));
        regs.close_call(inner);
        assert_eq!(regs.top(), Reg::new(9));
        assert_eq!(outer.args(), 2);
        regs.close_call(outer);
        assert_eq!(regs.top(), Reg::new(3));
        assert_eq!(regs.framesize(), 14);
    }

    #[test]
    fn collapsing_keeps_one_argument_slot() {
        let mut regs = Registers::new(1);
        let mut window = regs.open_call();
        let base = window.base();
        for _ in 0..3 {
            let _arg = regs.call_arg(&mut window);
        }
        regs.collapse_args(&mut window);
        assert_eq!((window.args(), regs.top()), (1, base.offset(1)));
        assert_eq!(
            regs.call_arg(&mut window),
            base.offset(1),
            "the keyword pack follows the list"
        );
        regs.close_call(window);
        assert_eq!(regs.top(), Reg::new(1));
    }

    #[test]
    #[should_panic(expected = "method call")]
    fn a_method_window_cannot_collapse() {
        let mut regs = Registers::new(0);
        let mut window = regs.open_call();
        let _receiver = regs.call_arg(&mut window);
        window.set_method();
        regs.collapse_args(&mut window);
    }

    #[test]
    #[should_panic(expected = "live inside the call window")]
    fn collapsing_requires_a_clean_window() {
        let mut regs = Registers::new(0);
        let mut window = regs.open_call();
        let _arg = regs.call_arg(&mut window);
        let _leak = regs.alloc();
        regs.collapse_args(&mut window);
    }

    #[test]
    #[should_panic(expected = "live inside the call window")]
    fn a_leaked_temporary_breaks_the_window() {
        let mut regs = Registers::new(0);
        let mut window = regs.open_call();
        let _arg = regs.call_arg(&mut window);
        let _leak = regs.alloc();
        regs.close_call(window);
    }

    #[test]
    #[should_panic(expected = "live inside the call window")]
    fn arguments_are_contiguous() {
        let mut regs = Registers::new(0);
        let mut window = regs.open_call();
        let _scratch = regs.alloc();
        let _arg = regs.call_arg(&mut window);
    }
}
