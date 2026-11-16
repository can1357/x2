//! The prototype's counting loop (`blueprint/proto.rs`) rebuilt on this crate's dispatch ABI:
//! five toy handler bodies, each wrapped by both drivers (threaded and match), running
//! `s = 0; i = 0; while i < N: s += 1; i += 1` encoded with the real opcode table.
#![feature(explicit_tail_calls, rust_preserve_none_cc)]
#![allow(
    incomplete_features,
    reason = "explicit_tail_calls may still be flagged incomplete on the pinned nightly"
)]

use core::hint::black_box;
use std::cell::Cell;

use abi::{
    BranchSense, CmpFlags, CmpOp, CmpOrdering, Ctl, Entry, Ins, Op, St, Thread, Value,
    branch_barrier,
};

/// Exit word for anything the toy interpreter does not handle.
const UNSUPPORTED: u64 = u64::MAX;
/// The loop test's `BR_CMP_VV` flags: jump back while `i < N`.
const LOOP_TEST: CmpFlags = CmpFlags::new(CmpOp::Lt, BranchSense::IfTrue);
/// Loop trip count.
const N: i64 = 100_000;

thread_local! {
    static SLOW_CALLS: Cell<u64> = const { Cell::new(0) };
}

/// The generic `+` fallback, with the slow-path signature of D3.
#[cold]
#[inline(never)]
extern "C" fn slow_add(_th: *mut Thread, a: u64, b: u64) -> u64 {
    SLOW_CALLS.set(SLOW_CALLS.get() + 1);
    let (a, b) = (Value::from_bits(a), Value::from_bits(b));
    if a.is_float() && b.is_float() {
        Value::from_f64(a.as_f64() + b.as_f64()).to_bits()
    } else {
        Value::NONE.to_bits()
    }
}

/// `LOAD_SMALLINT A, sD`.
#[inline(always)]
const unsafe fn op_load_smallint(st: &mut St) -> Ctl {
    let value = Value::int(st.sd() as i64).unwrap();
    // SAFETY: the test program only names registers inside its frame.
    unsafe { st.w(st.a(), value) };
    Ctl::Next
}

/// `LOAD_CONST A, D`.
#[inline(always)]
const unsafe fn op_load_const(st: &mut St) -> Ctl {
    // SAFETY: the test program's registers and constants are in bounds.
    unsafe { st.w(st.a(), st.k(st.d())) };
    Ctl::Next
}

/// `ADDVV A, B, C` with the INT×INT fast path (V4).
#[inline(always)]
unsafe fn op_addvv(st: &mut St) -> Ctl {
    // SAFETY: the test program only names registers inside its frame.
    unsafe {
        let (x, y) = (st.r(st.b()), st.r(st.c()));
        if x.is_int()
            && y.is_int()
            && let Some(sum) = x.int_add(y)
        {
            st.w(st.a(), sum);
            return Ctl::Next;
        }
        let sum = slow_add(st.th, x.to_bits(), y.to_bits());
        st.w(st.a(), Value::from_bits(sum));
    }
    Ctl::Next
}

/// `BR_CMP_VV A, B, LT + X:J32`, ints only.
#[inline(always)]
unsafe fn op_br_cmp_vv(st: &mut St) -> Ctl {
    // SAFETY: the registers are in the frame, the X word follows the core word, and the
    // jump target is an instruction start.
    unsafe {
        let (x, y) = (st.r(st.a()), st.r(st.b()));
        let displacement = st.fetch().x_displacement();
        let Some(flags) = CmpFlags::from_u8(st.c() as u8) else {
            return Ctl::Exit(UNSUPPORTED);
        };
        if !(flags.op().is_ordering() && x.is_int() && y.is_int()) {
            return Ctl::Exit(UNSUPPORTED);
        }
        if flags.taken(CmpOrdering::from_ordering(x.int_cmp(y))) {
            branch_barrier();
            st.jump(displacement);
        }
    }
    Ctl::Next
}

/// `RETURN A`: leaves the driver with `R[A]`.
#[inline(always)]
const unsafe fn op_return(st: &mut St) -> Ctl {
    // SAFETY: the test program only names registers inside its frame.
    Ctl::Exit(unsafe { st.r(st.a()) }.to_bits())
}

/// Generates one threaded handler per body, the dispatch table, and the match driver.
macro_rules! toy_ops {
    ($( $op:ident $handler:ident $body:ident ),* $(,)?) => {
        $(
            unsafe extern "rust-preserve-none" fn $handler(
                pc: *const Ins,
                base: *mut Value,
                kbase: *const Value,
                dispatch: *const Entry,
                th: *mut Thread,
                ins: Ins,
            ) -> u64 {
                let mut st = St { pc, base, kbase, th, ins };
                // SAFETY: the driver passed a valid frame and code pointer; `dispatch` is
                // the 256-entry `TABLE`, so every opcode byte indexes it.
                unsafe {
                    match $body(&mut st) {
                        Ctl::Next => {
                            let next = st.fetch();
                            become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                                st.pc, st.base, st.kbase, dispatch, st.th, next,
                            )
                        }
                        Ctl::Raise => UNSUPPORTED,
                        Ctl::Exit(word) => word,
                    }
                }
            }
        )*

        static TABLE: [Entry; 256] = {
            let mut table = [Entry(h_unsupported); 256];
            $( table[Op::$op as usize] = Entry($handler); )*
            table
        };

        /// The `loop { match }` driver over the same bodies.
        #[inline(never)]
        unsafe fn run_match(
            code: *const Ins,
            base: *mut Value,
            kbase: *const Value,
            th: *mut Thread,
        ) -> u64 {
            let mut st = St { pc: code, base, kbase, th, ins: Ins::from_bits(0) };
            loop {
                // SAFETY: the program is valid and ends in RETURN, so `pc` stays inside it
                // and every body sees a frame and constants that hold its operands.
                let ctl = unsafe {
                    st.ins = st.fetch();
                    match st.ins.op() {
                        $( Some(Op::$op) => $body(&mut st), )*
                        _ => Ctl::Exit(UNSUPPORTED),
                    }
                };
                match ctl {
                    Ctl::Next => {}
                    Ctl::Raise => return UNSUPPORTED,
                    Ctl::Exit(word) => return word,
                }
            }
        }
    };
}

/// Table filler for opcodes the toy interpreter does not implement.
const unsafe extern "rust-preserve-none" fn h_unsupported(
    _pc: *const Ins,
    _base: *mut Value,
    _kbase: *const Value,
    _dispatch: *const Entry,
    _th: *mut Thread,
    _ins: Ins,
) -> u64 {
    UNSUPPORTED
}

toy_ops! {
    LOAD_SMALLINT h_load_smallint op_load_smallint,
    LOAD_CONST    h_load_const    op_load_const,
    ADDVV         h_addvv         op_addvv,
    BR_CMP_VV     h_br_cmp_vv     op_br_cmp_vv,
    RETURN        h_return        op_return,
}

/// The threaded driver: dispatches the first instruction; handlers chain with `become`.
#[inline(never)]
unsafe fn run_threaded(
    code: *const Ins,
    base: *mut Value,
    kbase: *const Value,
    th: *mut Thread,
) -> u64 {
    // SAFETY: `code` points at a valid program and `TABLE` covers every opcode byte.
    unsafe {
        let ins = *code;
        (TABLE[usize::from(ins.op_byte())].0)(code.add(1), base, kbase, TABLE.as_ptr(), th, ins)
    }
}

type Driver = unsafe fn(*const Ins, *mut Value, *const Value, *mut Thread) -> u64;

/// `r0 = s, r1 = i, r2 = N, r3 = 1`.
const fn counting_loop() -> [Ins; 9] {
    [
        Ins::aj(Op::LOAD_SMALLINT, 0, 0),
        Ins::aj(Op::LOAD_SMALLINT, 1, 0),
        Ins::ad(Op::LOAD_CONST, 2, 0),
        Ins::aj(Op::LOAD_SMALLINT, 3, 1),
        Ins::abc(Op::ADDVV, 0, 0, 3),
        Ins::abc(Op::ADDVV, 1, 1, 3),
        Ins::abc(Op::BR_CMP_VV, 1, 2, LOOP_TEST.to_u8()),
        Ins::x_jump(-4),
        Ins::ad(Op::RETURN, 0, 0),
    ]
}

fn run(driver: Driver) -> (Value, u64) {
    SLOW_CALLS.set(0);
    let code = counting_loop();
    let constants = [Value::int(N).unwrap()];
    let mut regs = [Value::NONE; 8];
    let span = regs.as_mut_ptr_range();
    let mut th = Thread::new(span.start, span.end);
    // SAFETY: the program is well formed, uses registers 0-3 of an 8-slot frame and
    // constant 0, and ends in RETURN.
    let word = unsafe {
        driver(
            black_box(code.as_ptr()),
            span.start,
            constants.as_ptr(),
            &raw mut th,
        )
    };
    (Value::from_bits(word), SLOW_CALLS.get())
}

#[test]
fn match_driver_counts_to_n_without_slow_calls() {
    let (result, slow_calls) = run(run_match);
    assert!(result.is_int(), "{result:?}");
    assert_eq!(result.as_int(), N);
    assert_eq!(slow_calls, 0);
}

#[test]
fn threaded_driver_counts_to_n_without_slow_calls() {
    let (result, slow_calls) = run(run_threaded);
    assert!(result.is_int(), "{result:?}");
    assert_eq!(result.as_int(), N);
    assert_eq!(slow_calls, 0);
}

#[test]
fn slow_path_runs_when_the_fast_path_does_not_apply() {
    SLOW_CALLS.set(0);
    let code = [Ins::abc(Op::ADDVV, 0, 1, 2), Ins::ad(Op::RETURN, 0, 0)];
    let mut regs = [Value::NONE, Value::from_f64(1.5), Value::from_f64(2.25)];
    let span = regs.as_mut_ptr_range();
    let mut th = Thread::new(span.start, span.end);
    for driver in [run_match as Driver, run_threaded] {
        // SAFETY: the program uses registers 0-2 of a 3-slot frame and ends in RETURN.
        let word = unsafe { driver(code.as_ptr(), span.start, [].as_ptr(), &raw mut th) };
        assert_eq!(Value::from_bits(word).as_f64(), 3.75);
    }
    assert_eq!(SLOW_CALLS.get(), 2);
}
