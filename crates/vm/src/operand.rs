//! Operand decoding for handler bodies: one body per opcode serves both the normal and the
//! `WIDE`-prefixed form (PLAN.md §2.6, codegen.md H6).
//!
//! Every body has the signature
//!
//! ```text
//! #[inline(always)]
//! pub unsafe fn NAME(st: &mut St, o: impl Operands) -> Ctl
//! ```
//!
//! and reads its fields through `o` (`o.a()`, `o.b()`, `o.c()`, `o.d()`, `o.sd()`), never
//! through `st.a()` and friends. The drivers instantiate each body twice: with [`Narrow`]
//! (8-bit A/B/C, 16-bit D, decoded from `st.ins`) in the hot threaded and `match` handlers,
//! and with [`WideOps`] (16-bit A, 16- or 32-bit B/C, 32-bit D) inside the cold widening path.
//! Normal handlers therefore never see wide operands, and no body is written twice.
//!
//! `o` also knows where the instruction starts ([`Operands::start`]), WIDE prefix included,
//! which is what `slow!` publishes as `th.pc` (D2): a body may fetch its X word whenever it
//! likes without disturbing that.
//!
//! **Fast and generic variants (D8).** The threaded handlers and the `match` loop run every
//! body first with [`Fast`] operands (`Operands::FAST`): there `slow!`, `slow_opt!` and
//! `generic!` leave the body with `Ctl::Exit(slow::BAIL)` instead of calling out, and the
//! driver re-runs the instruction from its first word with the generic operands ([`Narrow`]),
//! out of line. So the fast variant contains no call on its paths to a bail and the hot
//! handlers stay leaves. A body therefore must not make a visible effect (a register, heap,
//! cache or thread write) before its first `slow!`/`generic!` on any path.

use abi::{Ins, St, Wide};

/// The decoded operand fields of the running instruction and the address of its first word.
pub trait Operands: Copy {
    /// True for either prefixed form.
    const WIDE: bool;
    /// True for the fast variant (D8): slow paths bail to the generic variant.
    const FAST: bool = false;

    /// [`Self::FAST`], for the macros.
    #[inline(always)]
    fn fast(self) -> bool {
        Self::FAST
    }

    /// The number of words before the core.
    #[inline(always)]
    fn prefix_words(self) -> usize {
        0
    }

    /// Field A.
    fn a(self) -> usize;
    /// Field B.
    fn b(self) -> usize;
    /// Field C.
    fn c(self) -> usize;
    /// Field D, unsigned.
    fn d(self) -> usize;
    /// Field D, sign-extended (16 bits, or 32 with `WIDE`).
    fn sd(self) -> isize;
    /// First word of the instruction: the `WIDE` prefix when there is one. This is the PC
    /// tracebacks, the exception table and `th.pc` use.
    fn start(self) -> *const Ins;
}

/// Operands of an unprefixed instruction, read from its core word.
#[derive(Clone, Copy, Debug)]
pub struct Narrow {
    ins: Ins,
    start: *const Ins,
}

impl Narrow {
    /// The operands of `st.ins`, whose core word sits just before `st.pc`. Call it before the
    /// body fetches any X word.
    #[inline(always)]
    pub const fn of(st: &St) -> Self {
        Self {
            ins: st.ins,
            start: st.pc.wrapping_sub(1),
        }
    }

    /// The operands of the unprefixed instruction whose core word is at `start`, for a
    /// continuation that finishes the instruction after its frame returned.
    ///
    /// # Safety
    /// `start` points at a verified instruction's core word.
    #[inline(always)]
    pub const unsafe fn at(start: *const Ins) -> Self {
        // SAFETY: caller contract.
        Self { ins: unsafe { *start }, start }
    }
}

impl Operands for Narrow {
    const WIDE: bool = false;

    #[inline(always)]
    fn a(self) -> usize {
        self.ins.a()
    }

    #[inline(always)]
    fn b(self) -> usize {
        self.ins.b()
    }

    #[inline(always)]
    fn c(self) -> usize {
        self.ins.c()
    }

    #[inline(always)]
    fn d(self) -> usize {
        self.ins.d()
    }

    #[inline(always)]
    fn sd(self) -> isize {
        self.ins.sd()
    }

    #[inline(always)]
    fn start(self) -> *const Ins {
        self.start
    }
}

/// The operands of [`Narrow`] in the fast variant of a body (D8).
#[derive(Clone, Copy, Debug)]
pub struct Fast(Narrow);

impl Fast {
    /// As [`Narrow::of`].
    #[inline(always)]
    pub const fn of(st: &St) -> Self {
        Self(Narrow::of(st))
    }
}

impl Operands for Fast {
    const WIDE: bool = false;
    const FAST: bool = true;

    #[inline(always)]
    fn a(self) -> usize {
        self.0.a()
    }

    #[inline(always)]
    fn b(self) -> usize {
        self.0.b()
    }

    #[inline(always)]
    fn c(self) -> usize {
        self.0.c()
    }

    #[inline(always)]
    fn d(self) -> usize {
        self.0.d()
    }

    #[inline(always)]
    fn sd(self) -> isize {
        self.0.sd()
    }

    #[inline(always)]
    fn start(self) -> *const Ins {
        self.0.start()
    }
}

/// Operands of a `WIDE`-prefixed instruction: the prefix supplies the high bytes.
#[derive(Clone, Copy, Debug)]
pub struct WideOps {
    wide: Wide,
    start: *const Ins,
}

impl WideOps {
    /// The operands of `wide`, whose prefix word is at `start`.
    #[inline(always)]
    pub const fn new(wide: Wide, start: *const Ins) -> Self {
        Self { wide, start }
    }
}

impl Operands for WideOps {
    const WIDE: bool = true;

    #[inline(always)]
    fn prefix_words(self) -> usize {
        self.wide.prefix_words()
    }

    #[inline(always)]
    fn a(self) -> usize {
        self.wide.a()
    }

    #[inline(always)]
    fn b(self) -> usize {
        self.wide.b()
    }

    #[inline(always)]
    fn c(self) -> usize {
        self.wide.c()
    }

    #[inline(always)]
    fn d(self) -> usize {
        self.wide.d()
    }

    #[inline(always)]
    fn sd(self) -> isize {
        self.wide.sd()
    }

    #[inline(always)]
    fn start(self) -> *const Ins {
        self.start
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::{null, null_mut};

    use abi::{Ins, Op, St, Wide};

    use super::{Narrow, Operands, WideOps};

    #[test]
    fn narrow_operands_come_from_the_core_word_and_start_one_word_back() {
        let words = [Ins::abc(Op::ADDVV, 1, 2, 3), Ins::aj(Op::JMP, 0, -5)];
        let mut st = St {
            pc: words.as_ptr().wrapping_add(1),
            base: null_mut(),
            kbase: null(),
            th: null_mut(),
            ins: words[0],
        };
        let o = Narrow::of(&st);
        assert_eq!((o.a(), o.b(), o.c()), (1, 2, 3));
        assert_eq!(o.start(), words.as_ptr());
        const { assert!(!Narrow::WIDE) };
        st.ins = words[1];
        st.pc = words.as_ptr().wrapping_add(2);
        assert_eq!(Narrow::of(&st).sd(), -5);
    }

    #[test]
    fn wide_operands_combine_prefix_and_core() {
        let [prefix, core] = Ins::wide_abc(Op::ADDVV, 300, 400, 500);
        let o = WideOps::new(Wide::new(prefix, core), null());
        assert_eq!((o.a(), o.b(), o.c()), (300, 400, 500));
        let [prefix, core] = Ins::wide_aj(Op::JMP, 0, -100_000);
        let o = WideOps::new(Wide::new(prefix, core), null());
        assert_eq!(o.sd(), -100_000);
        const { assert!(WideOps::WIDE) };
    }
}
