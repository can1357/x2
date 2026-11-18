//! Call windows (PLAN §2.5 F2) and iteration, as the lowering modules stage them.
//!
//! A call is staged in a window opened at the register watermark: the callee goes to
//! `B-2`, arguments to `B, B+1, …` in source order, each evaluated after the previous one
//! is in place. Nothing else may stay allocated inside the window, which the register
//! allocator checks, so no live temporary sits at or above `B-4` when the call runs.

use abi::Op;
use frontend::ast::Name;

use crate::code::{Constant, IterSite};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::{Count, Flags, Label, Reg, Site};
use crate::opflags::YIELD_DELEGATED;
use crate::regs::CallWindow;

/// An iterator held in a temporary for the duration of a loop, with its cache site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Iter {
    /// The iterator's register; release it when the loop ends.
    pub reg: Reg,
    site: Site,
}

/// A `for` loop being emitted in PLAN §2.6's rotated shape.
///
/// ```text
///       GET_ITER it, iterable
///       JMP next
/// body: (loop header) … the target is stored from `item` …
/// next: ITER_NEXT item, it → body        the back edge; falls through when exhausted
///       … else clause …
/// ```
#[must_use = "a for loop must be ended"]
#[derive(Debug, PartialEq, Eq)]
pub struct ForLoop {
    iter: Iter,
    item: Reg,
    body: Label,
    next: Label,
}

impl ForLoop {
    /// Where `continue` jumps: the `ITER_NEXT` at the bottom.
    pub const fn next(&self) -> Label {
        self.next
    }
}

impl Compiler<'_> {
    /// Opens a call window at the watermark.
    pub fn open_call(&mut self) -> CallWindow {
        self.regs().open_call()
    }

    /// Reserves the next argument slot of `call`.
    pub fn call_arg(&mut self, call: &mut CallWindow) -> Reg {
        self.regs().call_arg(call)
    }

    /// Looks up method `attr` on `receiver` for `call`, whose only argument slot so far is
    /// the receiver's.
    ///
    /// The callable goes to `B-2` and the receiver or `NoSelf` to `B` (F6), so the call
    /// becomes `CALL_METHOD`. `receiver` is the slot `B` itself or any register the receiver
    /// already sits in (a local is read in place, with no copy into the window). A method
    /// call with keyword arguments uses `load_attr` and `CALL_KW`.
    pub fn load_method(&mut self, call: &mut CallWindow, receiver: Reg, attr: Name) {
        assert!(
            call.args() == 1 && !call.is_method(),
            "LOAD_METHOD follows the receiver slot, reserved as the only argument"
        );
        let site = self.attr_site(attr);
        self.emit()
            .abc(Op::LOAD_METHOD, call.callee(), receiver, site);
        call.set_method();
    }

    /// Looks up method `attr` of `super(…)` for `call`, whose only argument slot so far is the
    /// receiver's: `LOAD_SUPER_METHOD` over the three-slot `window` (`super`, the class, the
    /// object; already released) with X `flags` (`opflags::SUPER_*`). The callable goes to
    /// `B-2` and the object or `NoSelf` to `B` (F6), as `load_method` leaves them.
    pub fn load_super_method(
        &mut self,
        call: &mut CallWindow,
        window: Reg,
        attr: Name,
        flags: u32,
    ) {
        assert!(
            call.args() == 1 && !call.is_method(),
            "LOAD_SUPER_METHOD follows the receiver slot, reserved as the only argument"
        );
        let site = self.attr_site(attr);
        self.emit().abcx(
            Op::LOAD_SUPER_METHOD,
            call.callee(),
            window,
            site,
            Flags(flags),
        );
        call.set_method();
    }

    /// Emits the call staged in `call` and closes the window.
    ///
    /// The last `kwnames.len()` arguments are keyword arguments with these names (`CALL_KW`).
    pub fn finish_call(&mut self, call: CallWindow, kwnames: &[Name]) -> ExprDesc {
        assert!(
            kwnames.len() <= call.args() as usize,
            "more keyword names than arguments"
        );
        let (op, count) = if call.is_method() {
            assert!(kwnames.is_empty(), "CALL_METHOD takes no keyword arguments");
            (Op::CALL_METHOD, call.args() - 1)
        } else if kwnames.is_empty() {
            (Op::CALL, call.args())
        } else {
            (Op::CALL_KW, call.args())
        };
        let kwnames = if kwnames.is_empty() {
            None
        } else {
            let ast = self.ast;
            let names = kwnames
                .iter()
                .map(|&name| self.emit().name(&ast[name]))
                .collect();
            Some(self.emit().constant(Constant::KwNames(names)))
        };
        let site = self.emit().call_site(kwnames);
        let ins = self
            .emit()
            .abcx(op, Reg::PENDING, call.base(), Count(count), site);
        self.regs().close_call(call);
        ExprDesc::Reloc(ins)
    }

    /// Turns the arguments staged in `call` so far into `CALL_EX`'s positional pack.
    ///
    /// Emits `BUILD_LIST B, B, #n` over the `n` staged arguments (reserving `B` first when
    /// `n` is 0), after which the window holds one argument: the exact list in `B`. Continue
    /// with `LIST_EXTEND`/`LIST_APPEND` on `call.base()`, reserve the keyword pack with
    /// `call_arg`, and finish with `finish_call_ex`. Used when arguments were staged before
    /// the call turned out to need `*`/`**` (a class header's body function and name).
    pub fn pack_positional(&mut self, call: &mut CallWindow) {
        if call.args() == 0 {
            let _ = self.call_arg(call);
            self.emit()
                .abc(Op::BUILD_LIST, call.base(), call.base(), Count(0));
            return;
        }
        self.emit()
            .abc(Op::BUILD_LIST, call.base(), call.base(), Count(call.args()));
        self.regs().collapse_args(call);
    }

    /// Emits `CALL_EX` for `call` and closes the window.
    ///
    /// The two arguments are the positional tuple and the keyword dict, or `None` when there
    /// are no keyword arguments.
    pub fn finish_call_ex(&mut self, call: CallWindow) -> ExprDesc {
        assert!(
            !call.is_method() && call.args() == 2,
            "CALL_EX takes the positional and keyword packs as its two arguments"
        );
        let site = self.emit().call_site(None);
        let ins = self
            .emit()
            .abcx(Op::CALL_EX, Reg::PENDING, call.base(), call.base(), site);
        self.regs().close_call(call);
        ExprDesc::Reloc(ins)
    }

    /// `iter(iterable)` (`GET_ITER`) or `aiter(iterable)` (`GET_AITER` for
    /// `IterSite::AsyncFor`) into a new temporary that holds the iterator.
    pub fn get_iter(&mut self, iterable: ExprDesc, purpose: IterSite) -> Iter {
        let iterable = self.materialize_any_reg(iterable);
        self.release(iterable);
        let reg = self.regs().alloc();
        let site = self.emit().iter_site(purpose);
        let op = if purpose == IterSite::AsyncFor {
            Op::GET_AITER
        } else {
            Op::GET_ITER
        };
        self.emit().adx(op, reg, iterable.reg(), site);
        Iter { reg, site }
    }

    /// An iterator already in `reg` (a comprehension's `.0` parameter): a new site, no
    /// `GET_ITER`.
    pub fn iter_in(&mut self, reg: Reg, purpose: IterSite) -> Iter {
        let site = self.emit().iter_site(purpose);
        Iter { reg, site }
    }

    /// Opens a `for` loop over `iter`: jumps to the bottom and starts the body, where each
    /// item arrives in `item`.
    ///
    /// `item` is the target's own slot when the target is a plain fast local (it is written
    /// only when there is an item), otherwise a temporary the body stores from.
    pub fn begin_for(&mut self, iter: Iter, item: Reg) -> ForLoop {
        let body = self.loop_label();
        let next = self.label();
        // CPython tests at the loop's top: the jump into x2's test has no counterpart.
        self.emit().jump_hidden(next);
        self.bind(body);
        self.emit().mark_bound(item);
        ForLoop {
            iter,
            item,
            body,
            next,
        }
    }

    /// Closes the body: binds the bottom and emits `ITER_NEXT`, the loop's back edge. Code
    /// emitted next runs when the iterator is exhausted.
    pub fn end_for(&mut self, l: ForLoop) {
        self.bind(l.next);
        self.emit()
            .abcx(Op::ITER_NEXT, l.item, l.iter.reg, l.iter.site, l.body);
    }

    /// `AITER_NEXT`: the await iterator of `anext(iter)` into `awaitable`, or a jump to
    /// `exhausted` when `__anext__` itself raises `StopAsyncIteration`.
    pub fn aiter_next(&mut self, iter: Iter, awaitable: Reg, exhausted: Label) {
        self.emit()
            .abcx(Op::AITER_NEXT, awaitable, iter.reg, iter.site, exhausted);
    }

    /// Drives the delegate in `delegate` to completion: the delegation loop of `await` and
    /// `yield from`. `delegate` must be the newest temporary (from `GET_AWAITABLE`,
    /// `GET_ITER` for `yield from`, `AITER_NEXT`, `ASYNC_WITH_ENTER`'s second slot moved
    /// down, or `ASYNC_WITH_EXIT`); the result replaces it as a `Temp`.
    ///
    /// ```text
    ///       LOAD_NONE v                    v = delegate + 1
    /// send: SEND v, delegate, v → done
    ///       YIELD v, v, YIELD_DELEGATED    a narrow YIELD resumes at its SEND (pc − 2)
    ///       [JMP send]                     only when v > 255: a WIDE YIELD resumes here
    /// done: MOVE delegate, v
    /// ```
    pub fn delegate(&mut self, delegate: Reg) -> ExprDesc {
        let value = self.regs().alloc();
        assert_eq!(
            value.index(),
            delegate.index() + 1,
            "the delegate must be the newest temporary"
        );
        self.emit().ad(Op::LOAD_NONE, value, ());
        let send = self.loop_label();
        let done = self.label();
        self.bind(send);
        self.emit().abcx(Op::SEND, value, delegate, value, done);
        self.emit()
            .abc(Op::YIELD, value, value, Flags(YIELD_DELEGATED));
        if value.index() > u32::from(u8::MAX) {
            // A WIDE-prefixed YIELD resumes at the next instruction, not at its SEND.
            self.jump(send);
        }
        self.bind(done);
        self.emit().ad(Op::MOVE, delegate, value);
        self.regs().free(value);
        ExprDesc::Temp(delegate)
    }
}
