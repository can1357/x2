//! `_x2.sig_*`: natives whose typed entries (ADR 0184) cover every argument and result kind
//! of [`NativeSig`], for the tests that run the boxed body and the typed entry on the same
//! arguments in every tier (`crates/cli/tests/jit_typed_calls.rs`).
//!
//! Each boxed body takes what compiled code passes to the typed entry (an int or a float
//! holding an integer in the kind's range, any number for a float kind, a bool for `Bool`)
//! and computes the same result, boxed as jit-ir.md §6.3 says: an integer result is an
//! immediate int when in range, otherwise the nearest float. Other arguments raise
//! (`TypeError`, `OverflowError`), in every tier alike: compiled code never passes them to the
//! entry.

use core::cell::Cell;

use abi::{Thread, Value};
use objects::{
    Exc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, int, to_abi,
};

thread_local! {
    /// The counter `sig_bump` adds to and `sig_count` reads (per thread, so tests running
    /// side by side do not see each other's).
    static COUNTER: Cell<i64> = const { Cell::new(0) };
}

/// Adds `x` to [`COUNTER`].
fn bump(x: i64) {
    COUNTER.with(|counter| counter.set(counter.get().wrapping_add(x)));
}

/// The integer `value` holds, when it is one in `low..=high`: an int, or a float with an
/// integral value.
fn integer(rt: &mut Rt, value: Value, low: i128, high: i128) -> PyResult<i128> {
    let x = if value.is_bool() {
        None
    } else if value.is_float() {
        let x = value.as_f64();
        if x.fract() == 0.0 {
            Some(x as i128)
        } else {
            return Err(rt.raise(Exc::ValueError, "the number is not an integer"));
        }
    } else {
        int::to_i64(value).map(i128::from)
    };
    let Some(x) = x else {
        return Err(rt.raise(Exc::TypeError, "an integer number is required"));
    };
    if (low..=high).contains(&x) {
        Ok(x)
    } else {
        Err(rt.raise(Exc::OverflowError, "the integer is out of the kind's range"))
    }
}

/// The double of a number argument (an int converts exactly in the JIT's range).
fn double(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_float() {
        return Ok(value.as_f64());
    }
    match int::to_i64(value).filter(|_| !value.is_bool()) {
        Some(x) => Ok(x as f64),
        None => Err(rt.raise(Exc::TypeError, "a number is required")),
    }
}

/// A signed integer result: an immediate int when in range, otherwise the nearest float.
fn signed(x: i64) -> Value {
    Value::int(x).unwrap_or_else(|| Value::from_f64(x as f64))
}

/// An unsigned integer result, as [`signed`].
fn unsigned(x: u64) -> Value {
    i64::try_from(x)
        .ok()
        .and_then(Value::int)
        .unwrap_or_else(|| Value::from_f64(x as f64))
}

/// Pure `(i64) -> T` natives: the sig, its entry and the boxed body, each `$f` of the
/// argument, the body's result boxed by `$box`.
macro_rules! narrowing {
    ($($sig:ident, $body:ident, $ty:ty, $ret:ident: $f:expr, $box:expr;)+) => {$(
        static $sig: NativeSig = {
            extern "C" fn entry(x: i64) -> $ty {
                ($f)(x)
            }
            NativeSig {
                entry: entry as *const (),
                thread: false,
                args: &[SigArg::I64],
                ret: SigRet::$ret,
                effects: SigEffects::PURE,
            }
        };

        fn $body(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
            let x = integer(rt, x, i128::from(i64::MIN), i128::from(i64::MAX))? as i64;
            Ok(($box)(($f)(x)))
        }
    )+};
}

narrowing! {
    SIG_I8, sig_i8, i8, I8: |x: i64| x as i8, |r: i8| signed(i64::from(r));
    SIG_I16, sig_i16, i16, I16: |x: i64| x as i16, |r: i16| signed(i64::from(r));
    SIG_I32, sig_i32, i32, I32: |x: i64| x as i32, |r: i32| signed(i64::from(r));
    SIG_U8, sig_u8, u8, U8: |x: i64| x as u8, |r: u8| signed(i64::from(r));
    SIG_U16, sig_u16, u16, U16: |x: i64| x as u16, |r: u16| signed(i64::from(r));
    SIG_U32, sig_u32, u32, U32: |x: i64| x as u32, |r: u32| signed(i64::from(r));
    SIG_SCALE, sig_scale, i64, I64: |x: i64| x.wrapping_shl(20), signed;
    SIG_BOOL, sig_bool, bool, Bool: |x: i64| x & 1 != 0, Value::from_bool;
}

/// `!x` of a `U64`.
static SIG_UNOT: NativeSig = {
    extern "C" fn entry(x: u64) -> u64 {
        !x
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[SigArg::U64],
        ret: SigRet::U64,
        effects: SigEffects::PURE,
    }
};

fn sig_unot(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = integer(rt, x, 0, i128::from(u64::MAX))?;
    Ok(unsigned(!(x as u64)))
}

/// Adds `2**47` with wrapping at the platform's pointer width.
extern "C" fn add_ptr(x: usize) -> usize {
    (x as u64).wrapping_add(1 << 47) as usize
}

static SIG_PTR: NativeSig = NativeSig {
    entry: add_ptr as *const (),
    thread: false,
    args: &[SigArg::Ptr],
    ret: SigRet::Ptr,
    effects: SigEffects::PURE,
};

fn sig_ptr(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = integer(rt, x, 0, usize::MAX as i128)?;
    Ok(unsigned(add_ptr(x as usize) as u64))
}

/// `not b` of a `Bool`.
static SIG_NOT: NativeSig = {
    extern "C" fn entry(b: bool) -> bool {
        !b
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[SigArg::Bool],
        ret: SigRet::Bool,
        effects: SigEffects::PURE,
    }
};

fn sig_not(rt: &mut Rt, _: Value, b: Value) -> PyResult<Value> {
    if !b.is_bool() {
        return Err(rt.raise(Exc::TypeError, "a bool is required"));
    }
    Ok(Value::from_bool(!b.as_bool()))
}

/// A double rounded to single precision.
static SIG_F32: NativeSig = {
    extern "C" fn entry(x: f64) -> f32 {
        x as f32
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[SigArg::F64],
        ret: SigRet::F32,
        effects: SigEffects::PURE,
    }
};

fn sig_f32(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = double(rt, x)?;
    Ok(Value::from_f64(f64::from(x as f32)))
}

/// A `float` argument (rounded by the caller) widened back.
static SIG_F32_IN: NativeSig = {
    extern "C" fn entry(x: f32) -> f64 {
        f64::from(x)
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[SigArg::F32],
        ret: SigRet::F64,
        effects: SigEffects::PURE,
    }
};

fn sig_f32_in(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = double(rt, x)?;
    Ok(Value::from_f64(f64::from(x as f32)))
}

/// Every narrow kind and both float kinds at once, summed as a double.
static SIG_MIX: NativeSig = {
    #[allow(clippy::too_many_arguments, reason = "one argument of each kind")]
    extern "C" fn entry(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: f32, h: f64) -> f64 {
        mix(a, b, c, d, e, f, g, h)
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[
            SigArg::I8,
            SigArg::U8,
            SigArg::I16,
            SigArg::U16,
            SigArg::I32,
            SigArg::U32,
            SigArg::F32,
            SigArg::F64,
        ],
        ret: SigRet::F64,
        effects: SigEffects::PURE,
    }
};

#[allow(clippy::too_many_arguments, reason = "one argument of each kind")]
fn mix(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: f32, h: f64) -> f64 {
    let ints = i64::from(a) + i64::from(b) + i64::from(c) + i64::from(d) + i64::from(e)
        - i64::from(f);
    ints as f64 + f64::from(g) * 0.5 + h
}

fn sig_mix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let a = integer(rt, args[0], i128::from(i8::MIN), i128::from(i8::MAX))? as i8;
    let b = integer(rt, args[1], 0, i128::from(u8::MAX))? as u8;
    let c = integer(rt, args[2], i128::from(i16::MIN), i128::from(i16::MAX))? as i16;
    let d = integer(rt, args[3], 0, i128::from(u16::MAX))? as u16;
    let e = integer(rt, args[4], i128::from(i32::MIN), i128::from(i32::MAX))? as i32;
    let f = integer(rt, args[5], 0, i128::from(u32::MAX))? as u32;
    let g = double(rt, args[6])? as f32;
    let h = double(rt, args[7])?;
    Ok(Value::from_f64(mix(a, b, c, d, e, f, g, h)))
}

/// Adds to [`COUNTER`]: writes memory, returns nothing.
static SIG_BUMP: NativeSig = {
    extern "C" fn entry(x: i64) {
        bump(x);
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[SigArg::I64],
        ret: SigRet::Void,
        effects: SigEffects::WRITES,
    }
};

fn sig_bump(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = integer(rt, x, i128::from(i64::MIN), i128::from(i64::MAX))?;
    bump(x as i64);
    Ok(Value::NONE)
}

/// Reads [`COUNTER`]: no argument, reads memory a call may write.
static SIG_COUNT: NativeSig = {
    extern "C" fn entry() -> i64 {
        COUNTER.get()
    }
    NativeSig {
        entry: entry as *const (),
        thread: false,
        args: &[],
        ret: SigRet::I64,
        effects: SigEffects::READS,
    }
};

fn sig_count(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(signed(COUNTER.get()))
}

/// `2 * x` of an `I32`, raising `ValueError` for a negative one.
static SIG_CHECKED: NativeSig = NativeSig {
    entry: checked_entry as *const (),
    thread: true,
    args: &[SigArg::I32],
    ret: SigRet::Value,
    effects: SigEffects::THROWS.union(SigEffects::ALLOCATES),
};

/// [`SIG_CHECKED`].
///
/// # Safety
/// `th` is the running thread, the caller's instruction published.
unsafe extern "C" fn checked_entry(th: *mut Thread, x: i32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(checked(rt, x))
}

fn checked(rt: &mut Rt, x: i32) -> PyResult<Value> {
    if x < 0 {
        return Err(rt.raise(Exc::ValueError, "negative"));
    }
    Ok(signed(2 * i64::from(x)))
}

fn sig_checked(rt: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    let x = integer(rt, x, i128::from(i32::MIN), i128::from(i32::MAX))? as i32;
    checked(rt, x)
}

/// A test native taking one argument.
const fn one(
    name: &'static str,
    f: fn(&mut Rt, Value, Value) -> PyResult<Value>,
    sig: &'static NativeSig,
) -> MethodDef {
    MethodDef::method(name, NativeFn::OneArg(f))
        .with_sig(sig)
        .with_doc("sig($module, x, /)\n--\n\nA typed-call test native (ADR 0184).")
}

/// The `_x2.sig_*` natives.
pub(super) static METHODS: &[MethodDef] = &[
    one("sig_i8", sig_i8, &SIG_I8),
    one("sig_i16", sig_i16, &SIG_I16),
    one("sig_i32", sig_i32, &SIG_I32),
    one("sig_u8", sig_u8, &SIG_U8),
    one("sig_u16", sig_u16, &SIG_U16),
    one("sig_u32", sig_u32, &SIG_U32),
    one("sig_scale", sig_scale, &SIG_SCALE),
    one("sig_bool", sig_bool, &SIG_BOOL),
    one("sig_unot", sig_unot, &SIG_UNOT),
    one("sig_ptr", sig_ptr, &SIG_PTR),
    one("sig_not", sig_not, &SIG_NOT),
    one("sig_f32", sig_f32, &SIG_F32),
    one("sig_f32_in", sig_f32_in, &SIG_F32_IN),
    one("sig_bump", sig_bump, &SIG_BUMP),
    one("sig_checked", sig_checked, &SIG_CHECKED),
    MethodDef::method("sig_mix", NativeFn::Positional { min: 8, max: 8, f: sig_mix })
        .with_sig(&SIG_MIX)
        .with_doc(
            "sig_mix($module, a, b, c, d, e, f, g, h, /)\n--\n\nA typed-call test native (ADR 0184).",
        ),
    MethodDef::method("sig_count", NativeFn::NoArgs(sig_count))
        .with_sig(&SIG_COUNT)
        .with_doc("sig_count($module, /)\n--\n\nA typed-call test native (ADR 0184)."),
];
