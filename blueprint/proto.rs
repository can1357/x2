//! Verified seed for `crates/abi` and `crates/vm`: the 8-byte NaN-boxed [`Value`] and the
//! "one handler body, two drivers" dispatch scheme from PLAN.md §2.2 and §2.7.
//!
//! Build and run (nightly):
//! ```text
//! rustc --edition=2024 -C opt-level=3 -C panic=abort blueprint/proto.rs -o /tmp/proto && /tmp/proto
//! ```
//! Prints `value checks ok`, then ns/iteration for both drivers on
//! `s = 0; i = 0; while i < N: s += 1; i += 1`.
#![feature(explicit_tail_calls, rust_preserve_none_cc)]
#![allow(incomplete_features, dead_code)]
use std::arch::asm;
use std::hint::black_box;
use std::time::Instant;

// ───────────────────────── Value: 8-byte NaN box ─────────────────────────

/// A Python value in 64 bits. Floats are stored raw; everything else lives in the
/// negative-quiet-NaN space as `NAN_BASE | k << 47 | payload47`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub struct Value(pub u64);

pub const NAN_BASE: u64 = 0xfff8_0000_0000_0000;
pub const fn tag(k: u64) -> u64 {
    NAN_BASE | (k << 47)
}
pub const K_INT: u64 = 1; // signed 47-bit integer
pub const K_BOOL: u64 = 2; // payload 0 / 1
pub const K_NONE: u64 = 3;
pub const K_SPECIAL: u64 = 4; // internal sentinels, see PLAN.md §2.2
pub const K_OBJ: u64 = 8; // any heap object without a dedicated kind
pub const K_STR: u64 = 9; // exact str
pub const K_LIST: u64 = 10; // exact list
pub const K_DICT: u64 = 11; // exact dict
pub const K_TUPLE: u64 = 12; // exact tuple
pub const K_BIGINT: u64 = 13; // exact int outside the 47-bit range
pub const K_FUNC: u64 = 14; // exact Python function
/// Every bit pattern below this is a float.
pub const TAGGED_MIN: u64 = tag(1);
/// Every bit pattern at or above this is a heap pointer. One unsigned compare for the GC.
pub const HEAP_MIN: u64 = tag(8);
pub const PAYLOAD_MASK: u64 = (1 << 47) - 1;
pub const INT_MIN: i64 = -(1 << 46);
pub const INT_MAX: i64 = (1 << 46) - 1;
pub const CANON_NAN: u64 = 0x7ff8_0000_0000_0000;

impl Value {
    pub const NONE: Value = Value(tag(K_NONE));
    pub const FALSE: Value = Value(tag(K_BOOL));
    pub const TRUE: Value = Value(tag(K_BOOL) | 1);

    /// Boxes a float. NaNs are reduced to the canonical quiet NaN (sign kept), so no float
    /// can alias a tagged value and arithmetic on stored floats stays untagged.
    #[inline(always)]
    pub fn from_f64(f: f64) -> Value {
        let b = f.to_bits();
        Value(if f.is_nan() { CANON_NAN | (b & (1 << 63)) } else { b })
    }
    #[inline(always)]
    pub fn is_float(self) -> bool {
        self.0 < TAGGED_MIN
    }
    #[inline(always)]
    pub fn as_f64(self) -> f64 {
        f64::from_bits(self.0)
    }
    #[inline(always)]
    pub fn is_kind(self, k: u64) -> bool {
        self.0 >> 47 == tag(k) >> 47
    }
    #[inline(always)]
    pub fn is_int(self) -> bool {
        self.is_kind(K_INT)
    }
    /// True for `int47` and `bool`: Python's `bool ⊂ int` in one compare.
    #[inline(always)]
    pub fn is_int_or_bool(self) -> bool {
        (self.0 >> 47).wrapping_sub(tag(K_INT) >> 47) <= 1
    }
    #[inline(always)]
    pub fn is_heap(self) -> bool {
        self.0 >= HEAP_MIN
    }
    /// `None` when `i` is outside `[INT_MIN, INT_MAX]`; the caller then allocates a bigint.
    #[inline(always)]
    pub fn int(i: i64) -> Option<Value> {
        ((i << 17) >> 17 == i).then(|| Value(tag(K_INT) | (i as u64 & PAYLOAD_MASK)))
    }
    /// Payload of an `int47` or `bool`, sign-extended.
    #[inline(always)]
    pub fn as_int(self) -> i64 {
        ((self.0 << 17) as i64) >> 17
    }
    /// Address of a heap value. The real crate rebuilds the pointer with
    /// `core::ptr::with_exposed_provenance_mut`.
    #[inline(always)]
    pub fn addr(self) -> usize {
        (self.0 & PAYLOAD_MASK) as usize
    }
    #[inline(always)]
    pub fn heap(k: u64, addr: usize) -> Value {
        debug_assert!(k >= 8 && addr as u64 <= PAYLOAD_MASK);
        Value(tag(k) | addr as u64)
    }
}

/// `a + b` for two `K_INT` values. Shifting the payloads to the top of the word makes the
/// CPU overflow flag exact for 47 bits (arm64: `lsl; adds; b.vs; orr`).
#[inline(always)]
pub fn int_add(a: Value, b: Value) -> Option<Value> {
    let (s, o) = ((a.0 << 17) as i64).overflowing_add((b.0 << 17) as i64);
    (!o).then(|| Value(tag(K_INT) | (s as u64 >> 17)))
}
#[inline(always)]
pub fn int_sub(a: Value, b: Value) -> Option<Value> {
    let (s, o) = ((a.0 << 17) as i64).overflowing_sub((b.0 << 17) as i64);
    (!o).then(|| Value(tag(K_INT) | (s as u64 >> 17)))
}
#[inline(always)]
pub fn int_lt(a: Value, b: Value) -> bool {
    ((a.0 << 17) as i64) < ((b.0 << 17) as i64)
}

/// Emits no instructions, but stops LLVM from turning `if c { pc = target }` into a
/// conditional select. A select makes PC depend on loaded data and serializes the whole
/// loop: measured 5.1 → 2.4 ns/iteration on the loop in `main`.
#[inline(always)]
pub fn branch_barrier() {
    unsafe { asm!("", options(nomem, nostack, preserves_flags)) }
}

// ───────────────── one handler body per opcode, two drivers ─────────────────

pub struct Thread {
    pub slow_calls: u64,
}

/// Interpreter state at an instruction boundary. Both drivers keep it in registers.
#[derive(Clone, Copy)]
pub struct St {
    pc: *const u32,
    base: *mut Value,
    kbase: *const Value,
    th: *mut Thread,
    ins: u32,
}

/// What a handler body tells its driver to do next.
pub enum Ctl {
    Next,
    Exit(u64),
}

impl St {
    #[inline(always)]
    fn a(&self) -> usize {
        (self.ins >> 8 & 0xff) as usize
    }
    #[inline(always)]
    fn c(&self) -> usize {
        (self.ins >> 16 & 0xff) as usize
    }
    #[inline(always)]
    fn b(&self) -> usize {
        (self.ins >> 24) as usize
    }
    #[inline(always)]
    fn d(&self) -> usize {
        (self.ins >> 16) as usize
    }
    #[inline(always)]
    fn sd(&self) -> i64 {
        (self.ins as i32 >> 16) as i64
    }
    #[inline(always)]
    unsafe fn r(&self, i: usize) -> Value {
        unsafe { *self.base.add(i) }
    }
    #[inline(always)]
    unsafe fn w(&self, i: usize, v: Value) {
        unsafe { *self.base.add(i) = v }
    }
    /// Fetches this instruction's payload word and steps over it.
    #[inline(always)]
    unsafe fn x(&mut self) -> u32 {
        unsafe {
            let x = *self.pc;
            self.pc = self.pc.add(1);
            x
        }
    }
}

#[cold]
#[inline(never)]
extern "C" fn slow_add(th: *mut Thread, a: u64, b: u64) -> u64 {
    unsafe { (*th).slow_calls += 1 }
    let (a, b) = (Value(a), Value(b));
    if a.is_float() && b.is_float() {
        Value::from_f64(a.as_f64() + b.as_f64()).0
    } else {
        Value::NONE.0
    }
}

#[inline(always)]
unsafe fn op_loadi(st: &mut St) -> Ctl {
    unsafe { st.w(st.a(), Value(tag(K_INT) | (st.sd() as u64 & PAYLOAD_MASK))) };
    Ctl::Next
}
#[inline(always)]
unsafe fn op_loadk(st: &mut St) -> Ctl {
    unsafe { st.w(st.a(), *st.kbase.add(st.d())) };
    Ctl::Next
}
#[inline(always)]
unsafe fn op_addvv(st: &mut St) -> Ctl {
    unsafe {
        let (x, y) = (st.r(st.b()), st.r(st.c()));
        if x.is_int() && y.is_int() && let Some(v) = int_add(x, y) {
            st.w(st.a(), v);
            return Ctl::Next;
        }
        let v = slow_add(st.th, x.0, y.0);
        st.w(st.a(), Value(v));
        Ctl::Next
    }
}
/// `BRLT A,B + X:J32`: jump by `J` words from the next instruction when `R[A] < R[B]`.
#[inline(always)]
unsafe fn op_brlt(st: &mut St) -> Ctl {
    unsafe {
        let (x, y) = (st.r(st.a()), st.r(st.b()));
        let j = st.x() as i32 as isize;
        if !(x.is_int() && y.is_int()) {
            return Ctl::Exit(u64::MAX);
        }
        if int_lt(x, y) {
            branch_barrier();
            st.pc = st.pc.offset(j);
        }
        Ctl::Next
    }
}
#[inline(always)]
unsafe fn op_ret(st: &mut St) -> Ctl {
    Ctl::Exit(unsafe { st.r(st.a()).0 })
}

type Handler = unsafe extern "rust-preserve-none" fn(
    *const u32,
    *mut Value,
    *const Value,
    *const Entry,
    *mut Thread,
    u32,
) -> u64;

/// Dispatch-table slot. A struct because a type alias cannot name itself.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Entry(Handler);

/// Declares the opcode set once and generates the opcode constants, one threaded handler
/// per opcode, the dispatch table, and the `match` driver.
macro_rules! ops {
    ($( $code:literal $NAME:ident $handler:ident $body:ident ),* $(,)?) => {
        $( pub const $NAME: u32 = $code; )*
        $(
            unsafe extern "rust-preserve-none" fn $handler(
                pc: *const u32, base: *mut Value, kbase: *const Value,
                disp: *const Entry, th: *mut Thread, ins: u32,
            ) -> u64 {
                unsafe {
                    let mut st = St { pc, base, kbase, th, ins };
                    match $body(&mut st) {
                        Ctl::Next => {
                            let ins = *st.pc;
                            become ((*disp.add((ins & 0xff) as usize)).0)(
                                st.pc.add(1), st.base, st.kbase, disp, th, ins)
                        }
                        Ctl::Exit(v) => v,
                    }
                }
            }
        )*
        static TABLE: [Entry; 256] = {
            let mut t = [Entry(h_ret); 256];
            $( t[$code] = Entry($handler); )*
            t
        };
        #[inline(never)]
        unsafe fn run_match(
            code: *const u32, base: *mut Value, kbase: *const Value, th: *mut Thread,
        ) -> u64 {
            unsafe {
                let mut st = St { pc: code, base, kbase, th, ins: 0 };
                loop {
                    st.ins = *st.pc;
                    st.pc = st.pc.add(1);
                    let ctl = match st.ins & 0xff {
                        $( $code => $body(&mut st), )*
                        _ => Ctl::Exit(u64::MAX),
                    };
                    if let Ctl::Exit(v) = ctl {
                        return v;
                    }
                }
            }
        }
    };
}
ops! {
    1 LOADI h_loadi op_loadi,
    2 LOADK h_loadk op_loadk,
    3 ADDVV h_addvv op_addvv,
    4 BRLT  h_brlt  op_brlt,
    5 RET   h_ret   op_ret,
}

#[inline(never)]
unsafe fn run_threaded(
    code: *const u32,
    base: *mut Value,
    kbase: *const Value,
    th: *mut Thread,
) -> u64 {
    unsafe {
        let ins = *code;
        (TABLE[(ins & 0xff) as usize].0)(code.add(1), base, kbase, TABLE.as_ptr(), th, ins)
    }
}

const fn abc(op: u32, a: u32, b: u32, c: u32) -> u32 {
    op | a << 8 | c << 16 | b << 24
}
const fn ad(op: u32, a: u32, d: u32) -> u32 {
    op | a << 8 | (d & 0xffff) << 16
}

fn check_values() {
    assert_eq!(TAGGED_MIN, 0xfff8_8000_0000_0000);
    assert_eq!(HEAP_MIN, 0xfffc_0000_0000_0000);
    let int = |i| Value::int(i).unwrap();
    for i in [0, 1, -1, INT_MAX, INT_MIN, 12_345_678_901_234, -68_765_432_109_876] {
        let v = int(i);
        assert!(v.is_int() && v.is_int_or_bool() && !v.is_float() && !v.is_heap());
        assert_eq!(v.as_int(), i);
    }
    assert!(Value::int(INT_MAX + 1).is_none() && Value::int(INT_MIN - 1).is_none());
    assert!(int_add(int(INT_MAX), int(1)).is_none());
    assert!(int_add(int(INT_MIN), int(-1)).is_none());
    assert!(int_sub(int(INT_MIN), int(1)).is_none());
    assert_eq!(int_add(int(INT_MAX), int(-1)).unwrap().as_int(), INT_MAX - 1);
    assert_eq!(int_add(int(-5), int(3)).unwrap().as_int(), -2);
    assert_eq!(int_sub(int(-5), int(3)).unwrap().as_int(), -8);
    assert!(int_lt(int(-5), int(3)) && !int_lt(int(3), int(-5)));

    let floats = [
        0.0, -0.0, 1.5, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::MAX, f64::MIN,
        f64::MIN_POSITIVE, f64::NAN, -f64::NAN, black_box(0.0) / 0.0, -(black_box(0.0) / 0.0),
        f64::from_bits(0xfffc_dead_beef_0001), f64::from_bits(u64::MAX),
    ];
    for f in floats {
        let v = Value::from_f64(f);
        assert!(v.is_float() && !v.is_heap() && !v.is_int_or_bool(), "{:x}", v.0);
        if f.is_nan() {
            assert!(v.as_f64().is_nan());
        } else {
            assert_eq!(v.as_f64().to_bits(), f.to_bits());
        }
        // Arithmetic on stored floats must never produce a tagged bit pattern.
        let x = v.as_f64();
        for g in [1.0, f64::NAN, -f64::NAN, f64::INFINITY] {
            for r in [x + g, x * g, -x, x - x, x / g, x.sqrt()] {
                assert!(black_box(r).to_bits() < TAGGED_MIN, "{:x} -> {:x}", v.0, r.to_bits());
            }
        }
    }
    for (v, heap, int_like) in [
        (Value::NONE, false, false),
        (Value::TRUE, false, true),
        (Value::FALSE, false, true),
        (Value(tag(K_SPECIAL)), false, false),
        (Value::heap(K_OBJ, 0x1_0000_1000), true, false),
        (Value::heap(K_FUNC, 0x7fff_ffff_fff0), true, false),
    ] {
        assert_eq!(v.is_heap(), heap);
        assert_eq!(v.is_int_or_bool(), int_like);
        assert!(!v.is_float());
    }
    let list = Value::heap(K_LIST, 0x1234_5678_9ab0);
    assert_eq!(list.addr(), 0x1234_5678_9ab0);
    assert!(list.is_kind(K_LIST) && !list.is_kind(K_OBJ));
    println!("value checks ok");
}

fn main() {
    check_values();

    // r0 = s, r1 = i, r2 = N, r3 = 1
    let n: i64 = 100_000_000;
    let code = [
        ad(LOADI, 0, 0),
        ad(LOADI, 1, 0),
        ad(LOADK, 2, 0),
        ad(LOADI, 3, 1),
        abc(ADDVV, 0, 0, 3),
        abc(ADDVV, 1, 1, 3),
        abc(BRLT, 1, 2, 0),
        (-4i32) as u32,
        ad(RET, 0, 0),
    ];
    let k = [Value::int(n).unwrap()];
    let mut th = Thread { slow_calls: 0 };
    type Run = unsafe fn(*const u32, *mut Value, *const Value, *mut Thread) -> u64;
    let drivers: [(&str, Run); 2] = [("match", run_match), ("threaded", run_threaded)];
    for _ in 0..3 {
        for (name, run) in drivers {
            let mut regs = [Value::NONE; 8];
            let t = Instant::now();
            let r = unsafe { run(black_box(code.as_ptr()), regs.as_mut_ptr(), k.as_ptr(), &mut th) };
            let ns = t.elapsed().as_nanos() as f64 / n as f64;
            assert_eq!(Value(r).as_int(), n);
            println!("{name:9} {ns:.3} ns/iteration");
        }
    }
    assert_eq!(th.slow_calls, 0);
}
