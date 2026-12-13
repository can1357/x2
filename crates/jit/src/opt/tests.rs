//! FOLD/CSE tests: golden IR text in → IR text out per rule family, and differential runs of
//! random straight-line programs through the reference interpreter before and after folding.

use std::collections::HashMap;

use abi::Value;

use super::{Opt, OptFlags};
use crate::ir::dump::dump;
use crate::ir::interp::{self, Config, Env, Exit, Outcome, Width};
use crate::ir::ops::{FPM_SQRT, SLOAD_TYPECHECK, UNBOX_INTS, conv_mode};
use crate::ir::parse::parse;
use crate::ir::{CallId, Field, IrBuf, IrOp, IrRef, IrType, Operand, SnapEntry};

// ── replay: an input trace emitted again through the optimiser ───────────────────────────

/// The constant of `out` equal to the constant `r` of `input`.
fn intern(out: &mut IrBuf, input: &IrBuf, r: IrRef) -> IrRef {
    let ins = input.ins(r);
    let payload = input.payload(r);
    let interned = match ins.op() {
        IrOp::KPRI => return r,
        IrOp::K32 => out.k32(ins.t, ins.op1 as u32 | ((ins.op2 as u32) << 16)),
        IrOp::KINT => out.kint(payload as i64),
        IrOp::KFLT => out.kflt(f64::from_bits(payload)),
        IrOp::KOBJ => out.kobj(ins.t, payload),
        IrOp::KPTR => out.kptr(payload),
        IrOp::KVAL => out.kval(payload),
        IrOp::KI64 => out.ki64(payload as i64),
        op => panic!("{} is not a constant", op.name()),
    };
    interned.expect("room for constants")
}

/// Pushes snapshot `n` of `input` into `out` with its value refs mapped.
fn push_snapshot(out: &mut IrBuf, input: &IrBuf, n: usize, map: &HashMap<u16, u16>) {
    let snap = input.snaps()[n];
    let mut entries = input.snap_entries(n as u32).to_vec();
    for entry in crate::ir::snap::records_mut(&mut entries) {
        *entry = entry.with_value(IrRef(map[&entry.value().0]));
    }
    out.snapshot(snap.pc, snap.topslot, snap.depth, snap.flags, &entries)
        .expect("room for snapshots");
}

/// Emits every instruction of `input` again through an optimiser with `flags` (constants
/// first, snapshots before the instruction they cover).
fn replay(input: &IrBuf, flags: OptFlags) -> IrBuf {
    replay_mapped(input, flags).0
}

/// [`replay`], also returning each input reference's replacement (0 for a dropped guard).
fn replay_mapped(input: &IrBuf, flags: OptFlags) -> (IrBuf, HashMap<u16, u16>) {
    let base = input.ins(IrRef::BASE);
    let mut out = IrBuf::new(input.id, input.start_pc, base.op1, base.op2);
    let mut opt = Opt::with_flags(flags);
    let mut map: HashMap<u16, u16> = HashMap::new();
    map.insert(0, 0);
    map.insert(IrRef::BASE.0, IrRef::BASE.0);
    map.insert(IrRef::TH.0, IrRef::TH.0);
    for r in input.const_refs() {
        let mapped = intern(&mut out, input, r);
        map.insert(r.0, mapped.0);
    }
    let snaps = input.snaps();
    let mut next = 0;
    for r in input.inst_refs().skip(2) {
        while let Some(snap) = snaps.get(next)
            && snap.ins <= r
        {
            push_snapshot(&mut out, input, next, &map);
            next += 1;
        }
        let ins = input.ins(r);
        let info = ins.op().info();
        let operand = |mode: Operand, value: u16| {
            if mode == Operand::Ref {
                map[&value]
            } else {
                value
            }
        };
        let (op1, op2) = (operand(info.op1, ins.op1), operand(info.op2, ins.op2));
        let folded = opt
            .emit(&mut out, ins.op(), ins.t, op1, op2)
            .expect("room for instructions");
        map.insert(r.0, folded.r().0);
    }
    while next < snaps.len() {
        push_snapshot(&mut out, input, next, &map);
        next += 1;
    }
    (out, map)
}

/// `program` with the constant of every `ABC`/`UGE` check that folding widened (or folded to
/// a constant) replaced by the constant `folded` checks: widening moves an exit earlier, so
/// the folded trace must agree with this program rather than with `program`.
fn widened(program: &IrBuf, folded: &IrBuf, map: &HashMap<u16, u16>) -> IrBuf {
    let mut reference = program.clone();
    for r in program.inst_refs() {
        let ins = program.ins(r);
        if !matches!(ins.op(), IrOp::ABC | IrOp::UGE) {
            continue;
        }
        let Some(&m) = map.get(&r.0).filter(|&&m| m != 0 && !IrRef(m).is_const()) else {
            continue;
        };
        let out = folded.ins(IrRef(m));
        if out.op() != ins.op() || map.get(&ins.op1) != Some(&out.op1) {
            continue;
        }
        let k = out.ref2();
        let Some(raw) = folded.const_raw(k) else {
            continue;
        };
        let kins = folded.ins(k);
        let mapped = match kins.op() {
            IrOp::KI64 => reference.ki64(raw as i64),
            IrOp::K32 => reference.k32(kins.t, raw as u32),
            _ => continue,
        }
        .expect("room for constants");
        reference.ins_mut(r).expect("an instruction").op2 = mapped.0;
    }
    reference
}

/// Replays `input` with every pass and compares the dump with `expected`'s.
fn check(input: &str, expected: &str) {
    check_with(input, expected, OptFlags::ALL);
}

/// Replays `input` with `flags` and compares the dump with `expected`'s.
fn check_with(input: &str, expected: &str, flags: OptFlags) {
    let input = parse(input).unwrap_or_else(|error| panic!("input: {error}"));
    let expected = parse(expected).unwrap_or_else(|error| panic!("expected: {error}"));
    let out = replay(&input, flags);
    assert_eq!(dump(&out), dump(&expected), "\n--- got:\n{}", dump(&out));
}

const HEADER: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
";

const FIXED: &str = "0000 ptr BASE #0 #0
0001 ptr TH
";

/// A trace text from its constant lines and instruction lines.
fn trace(consts: &str, body: &str) -> String {
    format!("{HEADER}{consts}{FIXED}{body}")
}

// ── golden tests ───────────────────────────────────────────────────────────────────────────

#[test]
fn zero_counts_fold_at_the_selected_width() {
    let mut buf = IrBuf::new(1, 0, 0, 0);
    let mut opt = Opt::with_flags(OptFlags::ALL);
    for (value, leading32, trailing32, leading64, trailing64) in [
        (0, 32, 32, 64, 64),
        (1i64 << 32, 32, 32, 31, 32),
        (i64::MIN | 8, 28, 3, 0, 3),
        (-1, 0, 0, 0, 0),
    ] {
        let x = buf.ki64(value).expect("constant");
        for (op, width, expected) in [
            (IrOp::CLZ, 32, leading32),
            (IrOp::CTZ, 32, trailing32),
            (IrOp::CLZ, 64, leading64),
            (IrOp::CTZ, 64, trailing64),
        ] {
            let result = opt.emit(&mut buf, op, IrType::I64, x.0, width).expect("emit");
            assert_eq!(buf.const_raw(result.r()), Some(expected));
        }
    }
}

#[test]
fn int_constants_fold_and_overflow_keeps_the_guard() {
    let consts = "k K004 int KINT 3
k K006 int KINT 4
k K008 int KINT 70368744177663
";
    let input = trace(
        consts,
        "0002 > int ADDOV K004 K006
0003 > int MULOV 0002 K006
0004 > int FLOORDIV K004 K006
0005 > int MOD K004 K006
0006 > int ADDOV K008 K004
0007 > nil LT K004 K006
0008 > nil GT K004 K006
0009 > int NEG K008
",
    );
    let expected = trace(
        &format!(
            "{consts}k K010 int KINT 7
k K012 int KINT 28
k K014 int KINT 0
k K016 int KINT -70368744177663
"
        ),
        "0002 > int ADDOV K008 K004
0003 > nil GT K004 K006
",
    );
    check(&input, &expected);
    let mut out = IrBuf::new(1, 0, 0, 0);
    let mut opt = Opt::new();
    let three = out.kint(3).expect("room");
    let max = out.kint(Value::INT_MAX).expect("room");
    let failed = opt
        .emit(&mut out, IrOp::ADDOV, IrType::INT.guarded(), max.0, three.0)
        .expect("room");
    assert_eq!(failed, super::Folded::Fail(IrRef::FIRST));
    assert_eq!(opt.failed(), Some(IrRef::FIRST));
}

#[test]
fn int_algebra() {
    let consts = "k K004 int KINT 0
k K006 int KINT 1
k K008 int KINT 2
k K010 int KINT -1
k K012 i64 KI64 0
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 > int MULOV 0003 K006
0005 > int MULOV 0002 K008
0006 > int SUBOV 0002 0002
0007 > int MULOV K010 0002
0008 > int NEG 0007
0009 > int FLOORDIV 0002 K006
0010 > int MOD 0002 K010
0011 > int ADDOV 0002 0002
0012 int BAND 0002 0002
0013 int BXOR 0002 0002
0014 int BXOR 0002 K010
0015 int BNOT 0014
0016 > int SUBOV 0002 K006
0017 > int PSHL 0002 K012
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 0002
0004 > int NEG 0002
0005 int BNOT 0002
0006 > int ADDOV 0002 K010
",
    );
    check(&input, &expected);
}

#[test]
fn power_of_two_divisors_become_masks_and_shifts() {
    let consts = "k K004 int KINT 8
k K006 i64 KI64 2147483648
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int MOD 0002 K004
0004 > int FLOORDIV 0002 K004
0005 i64 CONV 0002 int.i64
0006 > i64 MOD 0005 K006
0007 > i64 FLOORDIV 0005 K006
",
    );
    let expected = trace(
        &format!(
            "{consts}k K008 int KINT 7
k K010 i64 KI64 3
k K012 i64 KI64 2147483647
k K014 i64 KI64 31
"
        ),
        "0002 > int SLOAD #0 #0x1
0003 int BAND 0002 K008
0004 > int PSAR 0002 K010
0005 i64 CONV 0002 int.i64
0006 i64 BAND 0005 K012
0007 i64 BSAR 0005 K014
",
    );
    check(&input, &expected);
}

#[test]
fn constant_python_right_shifts_saturate_and_reassociate() {
    let consts = "k K004 i64 KI64 70
k K006 i64 KI64 2
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > i64 PSAR 0003 K004
0005 > i64 PSAR 0004 K006
0006 > int PSAR 0002 K004
",
    );
    let expected = trace(
        &format!("{consts}k K008 i64 KI64 63\n"),
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 BSAR 0003 K008
0005 > int PSAR 0002 K004
",
    );
    check(&input, &expected);
}

#[test]
fn power_of_two_multipliers_become_shifts() {
    let consts = "k K004 i64 KI64 16
k K006 i64 KI64 6
k K008 i64 KI64 -16
k K010 i64 KI64 2
k K012 int KINT 16
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 MUL 0003 K004
0005 i64 MUL 0003 K006
0006 i64 MUL 0003 K008
0007 i64 MUL 0003 K010
0008 > int MULOV 0002 K012
",
    );
    let expected = trace(
        &format!("{consts}k K014 i64 KI64 4\n"),
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 BSHL 0003 K014
0005 i64 MUL 0003 K006
0006 i64 NEG 0004
0007 i64 ADD 0003 0003
0008 > int MULOV 0002 K012
",
    );
    check(&input, &expected);
}

#[test]
fn reciprocal_omits_sign_correction_only_for_nonnegative_dividends() {
    for lower in [-1, 0, 1] {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        buf.snapshot(1, 16, 0, 0, &[]).expect("room");
        let x = buf.emit(IrOp::SLOAD, IrType::INT.guarded(), 0, SLOAD_TYPECHECK).expect("room");
        let k = buf.kint(lower).expect("room");
        buf.emit(IrOp::GE, IrType::NIL.guarded(), x.0, k.0).expect("room");
        let d = buf.kint(7).expect("room");
        let rem = buf.emit(IrOp::MOD, IrType::INT.guarded(), x.0, d.0).expect("room");
        buf.snapshot(9999, 16, 0, 0, &[SnapEntry::new(LOADED_SLOTS, rem, 0)]).expect("room");
        let (folded, _) = replay_mapped(&buf, OptFlags::ALL);
        assert_eq!(folded.inst_refs().any(|r| folded.op(r) == IrOp::BSAR), lower < 0);
    }
}

#[test]
fn constant_divisors_share_the_floor_quotient() {
    for (t, min, max) in [
        (IrType::INT, Value::INT_MIN, Value::INT_MAX),
        (IrType::I64, i64::MIN, i64::MAX),
    ] {
        let divisors = [
            3,
            6,
            7,
            (1 << 31) - 1,
            (1 << 32) + 1,
            max / 2,
            max / 2 + 2,
            max - 1,
            max,
        ];
        for d in divisors
            .into_iter()
            .flat_map(|d| [d, -d])
            .chain([-2, min])
        {
            let magnitude = i128::from(d).abs();
            let mut buf = IrBuf::new(1, 0, 0, 0);
            buf.snapshot(1, 16, 0, 0, &[]).expect("room");
            let (x, k) = if t == IrType::INT {
                (
                    buf.emit(IrOp::SLOAD, t.guarded(), 0, SLOAD_TYPECHECK)
                        .expect("room"),
                    buf.kint(d).expect("room"),
                )
            } else {
                let addr = buf.kptr(FRAME).expect("room");
                (
                    buf.emit(IrOp::XLOAD, t, addr.0, crate::ir::ops::XLOAD_WIDTH)
                        .expect("room"),
                    buf.ki64(d).expect("room"),
                )
            };
            // Exercise both emission orders: the quotient can be used by either result first.
            let ops = if d % 2 == 0 {
                [IrOp::MOD, IrOp::FLOORDIV]
            } else {
                [IrOp::FLOORDIV, IrOp::MOD]
            };
            let results = ops.map(|op| buf.emit(op, t.guarded(), x.0, k.0).expect("room"));
            let entries = [
                SnapEntry::new(LOADED_SLOTS, results[0], 0),
                SnapEntry::new(LOADED_SLOTS + 1, results[1], 0),
            ];
            buf.snapshot(9999, 16, 0, 0, &entries).expect("room");
            let (folded, mapped) = replay_mapped(&buf, OptFlags::ALL);
            crate::ir::verify::verify(&folded, None).expect("expanded IR verifies");
            assert_eq!(
                folded
                    .inst_refs()
                    .filter(|&r| folded.op(r) == IrOp::UMULH)
                    .count(),
                usize::from(!d.unsigned_abs().is_power_of_two()),
                "divisor {d}: at most one multiply-high for // and %",
            );
            assert!(
                !folded
                    .inst_refs()
                    .any(|r| matches!(folded.op(r), IrOp::FLOORDIV | IrOp::MOD))
            );
            for result in results {
                assert_eq!(folded.ty(IrRef(mapped[&result.0])), t);
            }

            // Check both signed bounds, the first and last interior multiples, and each
            // side of the origin. `min / d` can round past the signed range when multiplied.
            let lo = (i128::from(min).div_euclid(magnitude) + 1) * magnitude;
            let hi = i128::from(max).div_euclid(magnitude) * magnitude;
            let dividends = [
                i128::from(min),
                i128::from(min) + 1,
                lo - 1,
                lo,
                lo + 1,
                -magnitude - 1,
                -magnitude,
                -magnitude + 1,
                -1,
                0,
                1,
                magnitude - 1,
                magnitude,
                magnitude + 1,
                hi - 1,
                hi,
                hi + 1,
                i128::from(max) - 1,
                i128::from(max),
            ];
            for x in dividends
                .into_iter()
                .filter_map(|x| i64::try_from(x).ok())
                .filter(|x| (min..=max).contains(x))
            {
                let frame = [if t == IrType::INT {
                    Value::int(x).expect("immediate").to_bits()
                } else {
                    x as u64
                }];
                let Outcome::Exit(exit) = run(&folded, &frame) else {
                    panic!("straight-line program exits");
                };
                assert_eq!(exit.pc, 9999, "{x} divided by {d} must not exit early");
                assert_eq!(exit.slots.len(), ops.len());
                for (slot, op) in exit.slots.iter().zip(ops) {
                    let actual = if slot.big {
                        slot.bits as i64
                    } else {
                        Value::from_bits(slot.bits).as_int()
                    };
                    let r = x % d;
                    let adjust = r != 0 && (r < 0) != (d < 0);
                    let expected = if op == IrOp::FLOORDIV {
                        x / d - i64::from(adjust)
                    } else {
                        r + if adjust { d } else { 0 }
                    };
                    assert_eq!(actual, expected, "{t:?}: {x} {op:?} {d}");
                }
            }
        }
    }
}

/// `%` and `//` by every power of two against the unfolded instructions, for both signs of
/// the dividend and the ends of the `int` and `i64` ranges.
#[test]
fn power_of_two_divisors_keep_floor_semantics() {
    let dividends = [
        Value::INT_MIN,
        Value::INT_MIN + 1,
        -(1 << 31) - 1,
        -(1 << 31),
        -1025,
        -1024,
        -9,
        -8,
        -7,
        -2,
        -1,
        0,
        1,
        2,
        7,
        8,
        9,
        1023,
        1024,
        (1 << 31) - 1,
        1 << 31,
        Value::INT_MAX - 1,
        Value::INT_MAX,
    ];
    for shift in 1..=45_u32 {
        let divisor = 1_i64 << shift;
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let k = buf.kint(divisor).expect("room");
        let wide_k = buf.ki64(divisor << 16).expect("room");
        let scale = buf.ki64(1 << 16).expect("room");
        let sixteen = buf.ki64(16).expect("room");
        buf.snapshot(1, 16, 0, 0, &[]).expect("room");
        let x = buf
            .emit(IrOp::SLOAD, IrType::INT.guarded(), 0, SLOAD_TYPECHECK)
            .expect("room");
        let rem = buf
            .emit(IrOp::MOD, IrType::INT.guarded(), x.0, k.0)
            .expect("room");
        let quot = buf
            .emit(IrOp::FLOORDIV, IrType::INT.guarded(), x.0, k.0)
            .expect("room");
        // The same on wide ints up to 2**62: `x * 2**16` by `divisor * 2**16`.
        let wide = buf
            .emit(
                IrOp::CONV,
                IrType::I64,
                x.0,
                conv_mode(IrType::INT, IrType::I64),
            )
            .expect("room");
        let wide = buf
            .emit(IrOp::MUL, IrType::I64, wide.0, scale.0)
            .expect("room");
        let wide_rem = buf
            .emit(IrOp::MOD, IrType::I64.guarded(), wide.0, wide_k.0)
            .expect("room");
        let wide_quot = buf
            .emit(IrOp::FLOORDIV, IrType::I64.guarded(), wide.0, wide_k.0)
            .expect("room");
        let wide_rem = buf
            .emit(IrOp::BSAR, IrType::I64, wide_rem.0, sixteen.0)
            .expect("room");
        buf.snapshot(2, 16, 0, 0, &[]).expect("room");
        let wide_rem = buf
            .emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                wide_rem.0,
                conv_mode(IrType::I64, IrType::INT),
            )
            .expect("room");
        let wide_quot = buf
            .emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                wide_quot.0,
                conv_mode(IrType::I64, IrType::INT),
            )
            .expect("room");
        let entries: Vec<SnapEntry> = [rem, quot, wide_rem, wide_quot]
            .into_iter()
            .enumerate()
            .map(|(slot, value)| SnapEntry::new(LOADED_SLOTS + slot as u32, value, 0))
            .collect();
        buf.snapshot(9999, 16, 0, 0, &entries).expect("room");
        let folded = replay(&buf, OptFlags::ALL);
        let text = dump(&folded);
        assert!(
            !text.contains(" MOD ") && !text.contains(" FLOORDIV "),
            "divisor 2**{shift} still divides:\n{text}"
        );
        for dividend in dividends {
            let frame = [Value::int(dividend).expect("immediate").to_bits()];
            let expected = summary(&run(&buf, &frame));
            assert_eq!(expected.1, 9999, "the reference runs to the end");
            let payload = |bits: u64| Value::from_bits(bits).as_int();
            assert_eq!(payload(expected.2[0].1), dividend.rem_euclid(divisor));
            assert_eq!(payload(expected.2[1].1), dividend.div_euclid(divisor));
            assert_eq!(
                summary(&run(&folded, &frame)),
                expected,
                "{dividend} by 2**{shift}\n{text}"
            );
        }
    }
}

#[test]
fn float_algebra_keeps_ieee_semantics() {
    let consts = "k K004 flt KFLT 0x3ff0000000000000
k K006 flt KFLT 0x4000000000000000
k K008 flt KFLT 0x0
k K010 flt KFLT 0x8000000000000000
k K012 flt KFLT 0x4010000000000000
";
    let input = trace(
        consts,
        "0002 > flt SLOAD #0 #0x1
0003 flt MUL 0002 K004
0004 flt ADD 0002 K008
0005 flt ADD 0002 K010
0006 flt SUB 0002 K008
0007 flt DIV 0002 K012
0008 flt MUL 0002 K006
0009 flt SUB 0002 0002
0010 flt ADD K004 K006
0011 > nil LT 0002 0002
0012 flt SUB 0002 K006
",
    );
    let expected = trace(
        &format!(
            "{consts}k K014 flt KFLT 0x3fd0000000000000
k K016 flt KFLT 0x4008000000000000
k K018 flt KFLT 0xc000000000000000
"
        ),
        "0002 > flt SLOAD #0 #0x1
0003 flt ADD 0002 K008
0004 flt MUL 0002 K014
0005 flt ADD 0002 0002
0006 flt SUB 0002 0002
0007 > nil LT 0002 0002
0008 flt ADD 0002 K018
",
    );
    check(&input, &expected);
}

#[test]
fn float_sign_and_rounding_folds_preserve_nan_and_signed_zero() {
    let consts = "k K004 int KINT 0
k K006 flt KFLT 0xbff0000000000000
k K008 flt KFLT 0x8000000000000000
k K010 flt KFLT 0x0
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil NE 0003 K004
0005 flt CONV 0002 int.flt
0006 flt CONV 0003 int.flt
0007 flt MUL 0005 K006
0008 flt DIV 0006 K006
0009 flt MUL 0007 0008
0010 flt DIV 0007 0008
0011 flt ADD 0005 0008
0012 flt SUB 0005 0008
0013 flt FPMATH 0005 floor
0014 flt FPMATH 0005 ceil
0015 flt FPMATH 0005 trunc
0016 > flt SLOAD #2 #0x1
0017 flt FPMATH 0016 floor
0018 flt FPMATH 0017 floor
0019 flt FPMATH 0016 sqrt
0020 flt FPMATH 0019 sqrt
0021 flt MUL 0016 K006
0022 flt DIV 0016 K006
0023 flt MIN 0016 K008
0024 flt MIN 0023 K010
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil NE 0003 K004
0005 flt CONV 0002 int.flt
0006 flt CONV 0003 int.flt
0007 flt NEG 0005
0008 flt NEG 0006
0009 flt MUL 0006 0005
0010 flt DIV 0005 0006
0011 flt SUB 0005 0006
0012 flt ADD 0006 0005
0013 > flt SLOAD #2 #0x1
0014 flt FPMATH 0013 floor
0015 flt FPMATH 0013 sqrt
0016 flt FPMATH 0015 sqrt
0017 flt MUL 0013 K006
0018 flt MIN 0013 K008
",
    );
    check(&input, &expected);
}

#[test]
fn float_domain_guards_drop_only_on_nonnegative_values() {
    // `UGE v 0.0` (a `math.sqrt` domain check) goes for squares, their sums and square
    // roots, and stays for a difference, a product of two values and a quotient (`x / -0.0`
    // is `-inf`).
    let consts = "k K004 flt KFLT 0x0
";
    let input = trace(
        consts,
        "0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt MUL 0002 0002
0005 flt MUL 0003 0003
0006 flt ADD 0004 0005
0007 > nil UGE 0006 K004
0008 flt SUB 0002 0003
0009 > nil UGE 0008 K004
0010 flt MUL 0002 0003
0011 > nil UGE 0010 K004
0012 flt FPMATH 0006 sqrt
0013 > nil UGE 0012 K004
0014 flt DIV 0004 0005
0015 > nil UGE 0014 K004
",
    );
    let expected = trace(
        consts,
        "0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt MUL 0002 0002
0005 flt MUL 0003 0003
0006 flt ADD 0005 0004
0007 flt SUB 0002 0003
0008 > nil UGE 0007 K004
0009 flt MUL 0003 0002
0010 > nil UGE 0009 K004
0011 flt FPMATH 0006 sqrt
0012 flt DIV 0004 0005
0013 > nil UGE 0012 K004
",
    );
    check(&input, &expected);
}

#[test]
fn binary32_round_trips_and_known_selects_fold() {
    let consts = "k K004 int KINT 1
k K006 int KINT 2
k K008 flt KFLT 0x7ff8000000000000
k K010 flt KFLT 0x3ff0000000000000
";
    // A pack/unpack pair is `FPMATH f32`; rounding twice and packing a rounded value round
    // once. A select of one value is that value; a compare of constants (NaN ones included)
    // or of one non-float value with itself picks a side; float self-compares stay (NaN).
    let input = trace(
        consts,
        "0002 > flt SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 u32 F32PACK 0002
0006 flt F32UNPACK 0005
0007 flt FPMATH 0006 f32
0008 u32 F32PACK 0007
0009 flt F32UNPACK 0008
0010 nil CARG 0003 0004
0011 bool CMPLT 0003 0004
0012 nil CARG 0002 0002
0013 flt SELECT 0011 0012
0014 bool CMPLT K004 K006
0015 int SELECT 0014 0010
0016 bool CMPLE 0003 0003
0017 int SELECT 0016 0010
0018 bool CMPNE 0004 0004
0019 int SELECT 0018 0010
0020 bool CMPNE K008 K008
0021 int SELECT 0020 0010
0022 bool CMPLT K008 K010
0023 int SELECT 0022 0010
0024 bool CMPEQ 0002 0002
0025 nil CARG 0006 0002
0026 flt SELECT 0024 0025
0027 int SELECT 0011 0010
snap 0 ins 0028 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 0:0009 1:0013 2:0015 3:0017 4:0019 5:0021 6:0023 7:0026 8:0027 ]
",
    );
    let expected = trace(
        consts,
        "0002 > flt SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 u32 F32PACK 0002
0006 flt FPMATH 0002 f32
0007 nil CARG 0003 0004
0008 bool CMPLT 0003 0004
0009 nil CARG 0002 0002
0010 bool CMPLT K004 K006
0011 bool CMPLE 0003 0003
0012 bool CMPNE 0004 0004
0013 bool CMPNE K008 K008
0014 bool CMPLT K008 K010
0015 bool CMPEQ 0002 0002
0016 nil CARG 0006 0002
0017 flt SELECT 0015 0016
0018 int MIN 0003 0004
snap 0 ins 0019 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 0:0006 1:0002 2:0003 3:0003 4:0004 5:0003 6:0004 7:0017 8:0018 ]
",
    );
    check(&input, &expected);
}

#[test]
fn select_of_integer_compare_folds_to_minmax_not_float() {
    let input = trace(
        "",
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 > flt SLOAD #2 #0x1
0007 > flt SLOAD #3 #0x1
0008 bool CMPLT 0002 0003
0009 nil CARG 0002 0003
0010 int SELECT 0008 0009
0011 nil CARG 0003 0002
0012 int SELECT 0008 0011
0013 bool CMPLE 0004 0005
0014 nil CARG 0004 0005
0015 i64 SELECT 0013 0014
0016 nil CARG 0005 0004
0017 i64 SELECT 0013 0016
0018 bool CMPLT 0006 0007
0019 nil CARG 0006 0007
0020 flt SELECT 0018 0019
snap 0 ins 0021 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ 0:0010 1:0012 2:0015 3:0017 4:0020 ]
",
    );
    let expected = trace(
        "",
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 > flt SLOAD #2 #0x1
0007 > flt SLOAD #3 #0x1
0008 bool CMPLT 0002 0003
0009 nil CARG 0002 0003
0010 int MIN 0002 0003
0011 nil CARG 0003 0002
0012 int MAX 0002 0003
0013 bool CMPLE 0004 0005
0014 nil CARG 0004 0005
0015 i64 MIN 0004 0005
0016 nil CARG 0005 0004
0017 i64 MAX 0004 0005
0018 bool CMPLT 0006 0007
0019 nil CARG 0006 0007
0020 flt SELECT 0018 0019
snap 0 ins 0021 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ 0:0010 1:0012 2:0015 3:0017 4:0020 ]
",
    );
    check(&input, &expected);
}

#[test]
fn binary32_rounded_arithmetic_narrows_to_f32() {
    let consts = "k K004 flt KFLT 0x3fe0000000000000
k K006 flt KFLT 0x3fb999999999999a
";
    // `FPMATH f32` of an operation on binary32 values whose `f32` forms are free (raw
    // element loads read again, a widened `f32`, an exact constant) is the `f32` operation,
    // widened; an inexact constant, or a load memory may have changed since, keeps it. A
    // widened binary32 value is already rounded.
    let input = trace(
        consts,
        "0002 u32 XLOAD 0000 #0x2
0003 flt F32UNPACK 0002
0004 u32 XLOAD 0001 #0x2
0005 flt F32UNPACK 0004
0006 flt SUB 0003 0005
0007 flt FPMATH 0006 f32
0008 flt MUL 0007 0007
0009 flt FPMATH 0008 f32
0010 flt ADD 0007 K004
0011 flt FPMATH 0010 f32
0012 flt ADD 0007 K006
0013 flt FPMATH 0012 f32
0014 flt FPMATH 0007 sqrt
0015 flt FPMATH 0014 f32
0016 flt DIV 0009 0007
0017 flt FPMATH 0016 f32
0018 flt FPMATH 0007 f32
0019 flt FPMATH 0003 f32
0020 nil XSTORE 0000 0013
0021 flt SUB 0005 0003
0022 flt FPMATH 0021 f32
snap 0 ins 0023 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 0:0009 1:0011 2:0013 3:0015 4:0017 5:0018 6:0019 7:0022 ]
",
    );
    let expected = trace(
        consts,
        "0002 u32 XLOAD 0000 #0x2
0003 flt F32UNPACK 0002
0004 u32 XLOAD 0001 #0x2
0005 flt F32UNPACK 0004
0006 flt SUB 0003 0005
0007 f32 XLOAD 0000 #0x2
0008 f32 XLOAD 0001 #0x2
0009 f32 SUB 0007 0008
0010 flt CONV 0009 f32.flt
0011 flt MUL 0010 0010
0012 f32 MUL 0009 0009
0013 flt CONV 0012 f32.flt
0014 flt ADD 0010 K004
0015 f32 CONV K004 flt.f32
0016 f32 ADD 0009 0015
0017 flt CONV 0016 f32.flt
0018 flt ADD 0010 K006
0019 flt FPMATH 0018 f32
0020 flt FPMATH 0010 sqrt
0021 f32 FPMATH 0009 sqrt
0022 flt CONV 0021 f32.flt
0023 flt DIV 0013 0010
0024 f32 DIV 0012 0009
0025 flt CONV 0024 f32.flt
0026 nil XSTORE 0000 0019
0027 flt SUB 0005 0003
0028 flt FPMATH 0027 f32
snap 0 ins 0029 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 0:0013 1:0017 2:0019 3:0022 4:0025 5:0010 6:0003 7:0028 ]
",
    );
    check(&input, &expected);
}

#[test]
fn wrapping_arithmetic_and_bitwise_identities() {
    let consts = "k K004 i64 KI64 3
k K006 i64 KI64 5
k K008 i64 KI64 0
";
    let input = trace(
        consts,
        "0002 i64 XLOAD 0000 #0x3
0003 i64 XLOAD 0001 #0x3
0004 i64 BOR 0002 0003
0005 i64 BAND 0004 0002
0006 i64 BAND 0002 0003
0007 i64 BOR 0006 0003
0008 i64 SUB 0002 0003
0009 i64 ADD 0008 0003
0010 i64 ADD 0002 0003
0011 i64 SUB 0010 0003
0012 > nil EQ 0008 K008
0013 i64 MUL 0002 K004
0014 i64 MUL 0013 K006
0015 i64 MIN 0002 K006
0016 i64 MIN 0015 K004
0017 i64 MAX 0002 K004
0018 i64 MAX 0017 K006
",
    );
    let expected = trace(
        &format!("{consts}k K010 i64 KI64 15\n"),
        "0002 i64 XLOAD 0000 #0x3
0003 i64 XLOAD 0001 #0x3
0004 i64 BOR 0003 0002
0005 i64 BAND 0003 0002
0006 i64 SUB 0002 0003
0007 i64 ADD 0003 0002
0008 > nil EQ 0003 0002
0009 i64 MUL 0002 K004
0010 i64 MUL 0002 K010
0011 i64 MIN 0002 K006
0012 i64 MIN 0002 K004
0013 i64 MAX 0002 K004
0014 i64 MAX 0002 K006
",
    );
    check(&input, &expected);
}

#[test]
fn compares_are_canonical_and_conversions_chain() {
    let consts = "k K004 int KINT 5
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil LT K004 0002
0005 > nil GT 0002 K004
0006 > nil GE 0002 0002
0007 > nil NE 0003 0003
0008 flt CONV 0002 int.flt
0009 flt CONV 0003 int.flt
0010 > nil ULT 0008 0009
0011 > int CONV 0008 flt.int
0012 i64 CONV 0002 int.i64
0013 flt CONV 0012 i64.flt
0014 > int CONV 0012 i64.int
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil GT 0002 K004
0005 > nil NE 0003 0003
0006 flt CONV 0002 int.flt
0007 flt CONV 0003 int.flt
0008 > nil GT 0003 0002
0009 i64 CONV 0002 int.i64
",
    );
    check(&input, &expected);
}

#[test]
fn compares_through_injective_conversions() {
    let consts = "k K004 flt KFLT 0x4014000000000000
k K006 flt KFLT 0x4016000000000000
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 > nil ULT 0004 0005
0007 flt CONV 0002 int.flt
0008 > nil UGE 0007 K004
0009 > nil GT K006 0007
0010 i64 XLOAD 0000 #0x3
0011 i64 XLOAD 0001 #0x3
0012 > int CONV 0010 i64.int
0013 > int CONV 0011 i64.int
0014 > nil EQ 0012 0013
0015 > nil GE 0012 0013
",
    );
    let expected = trace(
        &format!("{consts}k K008 int KINT 5\n"),
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 > nil UGT 0003 0002
0007 flt CONV 0002 int.flt
0008 > nil GE 0002 K008
0009 > nil LT 0007 K006
0010 i64 XLOAD 0000 #0x3
0011 i64 XLOAD 0001 #0x3
0012 > int CONV 0010 i64.int
0013 > int CONV 0011 i64.int
0014 > nil EQ 0011 0010
0015 > nil LE 0013 0012
",
    );
    check(&input, &expected);
}

#[test]
fn constant_guards_prove_equality_inequality_and_unsigned_bounds() {
    let consts = "k K004 int KINT -1
k K006 int KINT 0
k K008 int KINT 5
k K010 int KINT 4
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > nil GT 0002 K010
0006 > nil NE 0002 K010
0007 > nil LE 0002 K008
0008 > nil EQ 0002 K008
0009 > nil UGT 0003 K010
0010 > nil UGE 0003 K008
0011 > nil NE 0003 K006
0012 > nil GT 0003 K010
0013 > nil ULT 0003 K004
0014 > nil ULE 0003 K004
0015 > nil EQ 0004 K008
0016 > nil NE 0004 K004
0017 > nil GE 0004 K008
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > nil GT 0002 K010
0006 > nil LE 0002 K008
0007 > nil UGT 0003 K010
0008 > nil GT 0003 K010
0009 > nil ULT 0003 K004
0010 > nil EQ 0004 K008
",
    );
    check(&input, &expected);
}

#[test]
fn signed_guards_imply_only_weaker_checks_in_the_same_loop_section() {
    let consts = "k K004 int KINT 10
k K006 int KINT 11
k K008 int KINT -2
k K010 int KINT -1
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil LT K004 0002
0005 > nil GE 0002 K006
0006 > nil GT 0002 K006
0007 > nil GE 0003 K006
0008 > nil LOOP
0009 > nil GE 0002 K004
0010 > nil LT 0003 K010
0011 > nil LE 0003 K008
0012 > nil LT 0003 K008
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil GT 0002 K004
0005 > nil GT 0002 K006
0006 > nil GE 0003 K006
0007 > nil LOOP
0008 > nil GE 0002 K004
0009 > nil LT 0003 K010
0010 > nil LT 0003 K008
",
    );
    check(&input, &expected);
}

#[test]
fn zero_tests_of_clamps_and_exclusive_ors_compare_the_operands() {
    // json_encode's loop body: `char == '"'` of a Latin-1 table char is `MIN(unit ^ 34, 1)`
    // tested against 0, which is `unit != 34`; a clamp at 0 is no such test.
    let consts = "k K004 i64 KI64 1
k K006 i64 KI64 34
k K008 i64 KI64 0
";
    let input = trace(
        consts,
        "snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > str SLOAD #0 #0x1
0003 u8 FLOAD 0002 str.data
0004 i64 CONV 0003 u8.i64
0005 i64 BXOR 0004 K006
0006 i64 MIN 0005 K004
0007 > nil NE 0006 K008
0008 i64 MIN 0005 K008
0009 > nil NE 0008 K008
",
    );
    let expected = trace(
        consts,
        "snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > str SLOAD #0 #0x1
0003 u8 FLOAD 0002 str.data
0004 i64 CONV 0003 u8.i64
0005 i64 BXOR 0004 K006
0006 i64 MIN 0005 K004
0007 > nil NE 0004 K006
0008 i64 MIN 0005 K008
0009 > nil NE 0008 K008
",
    );
    check(&input, &expected);
}

#[test]
fn boxing_and_type_guards() {
    let consts = "k K004 val KVAL 0xfff8800000000005
k K006 val KVAL 0xfff9800000000000
k K008 int KINT 5
k K010 val KVAL 0xfffa000000000003
";
    let input = trace(
        consts,
        "0002 val SLOAD #0 #0x0
0003 > int UNBOX 0002 #0
0004 val BOX 0003
0005 > int UNBOX 0002 #0
0006 > str UNBOX 0002 #0
0007 > int UNBOX K004 #0
0008 > nil EQ 0002 K006
0009 val BOX 0003
0010 > nil EQ 0009 K004
0011 > int ADDOV 0003 K008
0012 val BOX 0011
0013 > nil NE 0012 K006
0014 > nil EQ 0012 K004
0015 > int UNBOX 0012 #1
0016 > nil ERRCHK K010
0017 > nil ERRCHK K006
",
    );
    let expected = trace(
        consts,
        "0002 val SLOAD #0 #0x0
0003 > int UNBOX 0002 #0
0004 > str UNBOX 0002 #0
0005 > nil EQ 0002 K006
0006 > nil EQ 0002 K004
0007 > int ADDOV 0003 K008
0008 val BOX 0007
0009 > nil EQ 0007 K008
0010 > nil ERRCHK K010
",
    );
    check(&input, &expected);
}

#[test]
fn bounds_checks() {
    let consts = "k K004 i64 KI64 3
k K006 i64 KI64 5
k K008 i64 KI64 2
k K010 i64 KI64 -1
k K012 i64 KI64 1
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x1
0005 i64 CONV 0004 int.i64
0006 > nil ABC 0005 K006
0007 > nil ABC 0005 K004
0008 > nil ABC 0005 K006
0009 > nil ABC 0005 0003
0010 + i64 ADD 0003 K012
0011 i64 ADD 0010 K010
0012 > nil ABC 0005 0011
0013 > nil ABC K006 K004
0014 > nil ABC K004 K006
0015 > nil LOOP
0016 > nil ABC 0003 0005
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x1
0005 i64 CONV 0004 int.i64
0006 > nil ABC 0005 K006
0007 > nil ABC 0005 0003
0008 + i64 ADD 0003 K012
0009 i64 ADD 0008 K010
0010 > nil ABC K004 K006
0011 > nil LOOP
",
    );
    check(&input, &expected);
    // Without ABC elimination the redundant checks stay (CSE still removes exact copies).
    let unoptimised = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x1
0005 i64 CONV 0004 int.i64
0006 > nil ABC 0005 K006
0007 > nil ABC 0005 K004
0008 > nil ABC 0005 0003
0009 + i64 ADD 0003 K012
0010 i64 ADD 0009 K010
0011 > nil ABC 0005 0010
0012 > nil ABC K004 K006
0013 > nil LOOP
0014 > nil ABC 0003 0005
",
    );
    check_with(&input, &unoptimised, OptFlags::ALL.without(OptFlags::ABC));
}

#[test]
fn bounds_checks_use_bounded_indices_and_dominating_signed_guards() {
    let consts = "k K004 i64 KI64 256
k K006 i64 KI64 255
k K008 i64 KI64 0
k K010 i64 KI64 8
k K012 i64 KI64 7
";
    let input = trace(
        consts,
        "0002 i64 XLOAD 0000 #0x3
0003 i64 XLOAD 0001 #0x3
0004 i64 BAND 0002 K006
0005 > nil ABC K004 0004
0006 > nil ABC K006 0004
0007 > i64 MOD 0002 K010
0008 > nil ABC K010 0007
0009 > nil ABC K012 0007
0010 > i64 MOD 0007 K010
0011 u8 CONV 0002 i64.u8
0012 i64 CONV 0011 u8.i64
0013 > nil ABC K004 0012
0014 > nil ABC K006 0012
0015 > nil LT 0002 0003
0016 > nil GE 0002 K008
0017 > nil ABC 0003 0002
0018 > nil LT 0002 K010
0019 > nil ABC K010 0002
",
    );
    let expected = trace(
        consts,
        "0002 i64 XLOAD 0000 #0x3
0003 i64 XLOAD 0001 #0x3
0004 i64 BAND 0002 K006
0005 > nil ABC K006 0004
0006 i64 BAND 0002 K012
0007 > nil ABC K012 0006
0008 u8 CONV 0002 i64.u8
0009 i64 CONV 0008 u8.i64
0010 > nil ABC K006 0009
0011 > nil GT 0003 0002
0012 > nil GE 0002 K008
0013 > nil LT 0002 K010
",
    );
    check(&input, &expected);
}

#[test]
fn word_offsets_reuse_only_dominating_same_length_checks_without_wrap() {
    // An earlier (base + hi) bounds a later nonnegative (base + lo), but
    // changing either SSA input invalidates the proof. At the extreme
    // offsets with base=INT_MIN+1, base+hi is 0 but base+lo wraps to 1.
    for (hi, lo, later_len, later_base, nonnegative, covered) in [
        (2, 1, 2, 4, true, true),
        (1, 2, 2, 4, true, false),
        (2, 1, 12, 4, true, false),
        (2, 1, 2, 5, true, false),
        (2, 1, 2, 4, false, false),
        (Value::INT_MAX, Value::INT_MIN, 2, 4, true, false),
    ] {
        let ge = if nonnegative { "0013 > nil GE 0010 K008\n" } else { "" };
        let mut buf = parse(&trace(&format!("k K004 int KINT {hi}
k K006 int KINT {lo}
k K008 i64 KI64 0
"), &format!("0002 i64 XLOAD 0000 #0x3
0003 i64 XLOAD 0001 #0x3
0004 > int SLOAD #0 #0x1
0005 > int SLOAD #1 #0x1
0006 int ADD 0004 K004
0007 i64 CONV 0006 int.i64
0008 > nil ABC 0002 0007
0009 int ADD {later_base:04} K006
0010 i64 CONV 0009 int.i64
0011 nil XSTORE 0000 0003
0012 i64 XLOAD 0000 #0x3
{ge}"))).unwrap();
        let len = IrRef(crate::ir::REF_BIAS + later_len);
        let index = IrRef(crate::ir::REF_BIAS + 10);
        let result = Opt::new().emit(&mut buf, IrOp::ABC, IrType::NIL.guarded(), len.0, index.0).unwrap();
        assert_eq!(result == super::Folded::Drop, covered, "{hi}, {lo}, {later_len}, {later_base}");
    }
}

#[test]
fn an_existing_remainder_supplies_bounds_before_divisor_lowering() {
    let mut buf = parse(&trace(
        "k K004 i64 KI64 5\n",
        "0002 i64 XLOAD 0000 #0x3
0003 > i64 MOD 0002 K004
",
    ))
    .expect("remainder IR");
    let index = buf.inst_refs().last().expect("remainder");
    let d = buf.ins(index).ref2();
    let mut opt = Opt::new();
    let nested = opt
        .emit(&mut buf, IrOp::MOD, IrType::I64.guarded(), index.0, d.0)
        .expect("nested remainder");
    assert_eq!(nested, super::Folded::Ref(index));
    let bounds = opt
        .emit(&mut buf, IrOp::ABC, IrType::NIL.guarded(), d.0, index.0)
        .expect("bounds check");
    assert_eq!(bounds, super::Folded::Drop);
}

#[test]
fn constant_checks_widen_within_one_side_of_the_loop() {
    let consts = "k K004 i64 KI64 3
k K006 i64 KI64 5
k K008 i64 KI64 7
k K010 val KVAL 0xfffa000000000000
k K012 val KVAL 0x3ff0000000000000
k K014 u32 K32 65280
k K015 u32 K32 256
k K016 u32 K32 768
k K017 u32 K32 1024
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
snap 0 ins 0004 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0004 > nil ABC 0003 K004
snap 1 ins 0005 pc 2 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0005 > nil ABC 0003 K006
snap 2 ins 0006 pc 3 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0006 > obj SLOAD #1 #0x1
0007 u32 FLOAD 0006 hdr.aux
0008 u32 BAND 0007 K014
0009 > nil UGE 0008 K015
0010 > nil UGE 0008 K016
0011 > nil UGE 0008 K015
0012 > flt SLOAD #2 #0x1
0013 val BOX 0012
0014 > nil NE 0013 K010
0015 > nil EQ 0013 K010
0016 > nil EQ 0013 K012
0017 > nil LOOP
0018 > nil ABC 0003 K008
0019 > nil UGE 0008 K017
",
    );
    // The first ABC and UGE are widened in place and keep their snapshot; checks after
    // `LOOP` never widen one before it. A boxed float is never the `UNBOUND` sentinel, but
    // its identity with a float constant stays a bit compare.
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
snap 0 ins 0004 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0004 > nil ABC 0003 K006
snap 1 ins 0005 pc 3 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0005 > obj SLOAD #1 #0x1
0006 u32 FLOAD 0005 hdr.aux
0007 u32 BAND 0006 K014
0008 > nil UGE 0007 K016
0009 > flt SLOAD #2 #0x1
0010 val BOX 0009
0011 > nil EQ 0010 K010
0012 > nil EQ 0010 K012
0013 > nil LOOP
0014 > nil UGE 0007 K017
",
    );
    check(&input, &expected);
}

#[test]
fn barriers_loads_and_cse_floors() {
    // Barriers follow their stores (jit-ir.md §10). One on a new object, one after no store,
    // a repeated one and one after immediate stores only all go; one after a heap store, after
    // a heap store to an unknown owner, and after a heap store that follows a collection point
    // stay.
    let consts = "k K004 i64 KI64 7
k K006 ptr KPTR 0x9000
k K008 int KINT 1
";
    let input = trace(
        consts,
        "0002 list NEWLIST #2
0003 nil OBAR 0002
0004 > list SLOAD #0 #0x1
0005 > tuple SLOAD #1 #0x1
0006 ptr FLOAD 0004 list.items
0007 ptr AREF 0006 K004
0008 nil ASTORE 0007 0005
0009 nil OBAR 0004
0010 nil OBAR 0004
0011 i64 FLOAD 0004 list.len
0012 i64 FLOAD 0004 list.len
0013 ptr FREF 0004 list.len
0014 nil FSTORE 0013 K004
0015 i64 FLOAD 0004 list.len
0016 i64 FLOAD 0005 tuple.len
0017 nil FSTORE 0013 K004
0018 i64 FLOAD 0005 tuple.len
0019 nil OBAR 0004
0020 val CALLS 0005 call:3
0021 nil XSTORE K006 0005
0022 nil OBAR 0004
0023 val CALLS 0005 call:3
0024 nil ASTORE 0007 0005
0025 nil OBAR 0004
0026 val CALLS 0005 call:3
0027 nil ASTORE 0007 K008
0028 nil OBAR 0004
0029 u32 FLOAD 0001 th.poll
0030 u32 FLOAD 0001 th.poll
0031 > nil POLL
0032 > nil POLL
",
    );
    let expected = trace(
        consts,
        "0002 list NEWLIST #2
0003 > list SLOAD #0 #0x1
0004 > tuple SLOAD #1 #0x1
0005 ptr FLOAD 0003 list.items
0006 ptr AREF 0005 K004
0007 nil ASTORE 0006 0004
0008 nil OBAR 0003
0009 i64 FLOAD 0003 list.len
0010 ptr FREF 0003 list.len
0011 nil FSTORE 0010 K004
0012 i64 FLOAD 0003 list.len
0013 i64 FLOAD 0004 tuple.len
0014 nil FSTORE 0010 K004
0015 val CALLS 0004 call:3
0016 nil XSTORE K006 0004
0017 nil OBAR 0003
0018 val CALLS 0004 call:3
0019 nil ASTORE 0006 0004
0020 nil OBAR 0003
0021 val CALLS 0004 call:3
0022 nil ASTORE 0006 K008
0023 u32 FLOAD 0001 th.poll
0024 u32 FLOAD 0001 th.poll
0025 > nil POLL
0026 > nil POLL
",
    );
    check(&input, &expected);
}

#[test]
fn compact_dict_barrier_is_elided_only_while_the_owner_is_fresh() {
    let input = trace(
        "k K004 obj KOBJ 0x1000\n",
        "0002 > dict NEWCOMPACTDICT K004 #2
0003 nil OBAR 0002
0004 > tuple NEWTUPLE #2
0005 nil OBAR 0002
0006 > dict NEWCOMPACTDICT K004 #2
0007 > nil LOOP
0008 nil OBAR 0006
",
    );
    let expected = trace(
        "k K004 obj KOBJ 0x1000\n",
        "0002 > dict NEWCOMPACTDICT K004 #2
0003 > tuple NEWTUPLE #2
0004 nil OBAR 0002
0005 > dict NEWCOMPACTDICT K004 #2
0006 > nil LOOP
0007 nil OBAR 0005
",
    );
    check_with(&input, &expected, OptFlags::FOLD);
}

#[test]
fn raw_integer_reassociation_and_shifts() {
    let consts = "k K004 i64 KI64 12
k K006 i64 KI64 10
k K008 i64 KI64 0
k K010 i64 KI64 -1
k K012 i64 KI64 70
k K014 i64 KI64 40
k K016 i64 KI64 30
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 BAND 0003 K004
0005 i64 BAND 0004 K006
0006 i64 BOR 0003 K008
0007 i64 BAND 0003 K010
0008 i64 BSHL 0003 K012
0009 i64 BSHL 0008 K014
0010 i64 BSHR 0003 K014
0011 i64 BSHR 0010 K016
0012 i64 BSAR K010 0003
0013 i64 ADD 0003 K008
0014 i64 SUB 0003 K004
0015 i64 SUB 0003 0003
0016 i64 MUL 0003 K006
0017 i64 MUL K006 0003
",
    );
    let expected = trace(
        &format!(
            "{consts}k K018 i64 KI64 8
k K020 i64 KI64 6
k K022 i64 KI64 46
k K024 i64 KI64 -12
"
        ),
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 BAND 0003 K004
0005 i64 BAND 0003 K018
0006 i64 BSHL 0003 K020
0007 i64 BSHL 0003 K022
0008 i64 BSHR 0003 K014
0009 i64 ADD 0003 K024
0010 i64 MUL 0003 K006
",
    );
    check(&input, &expected);
}

#[test]
fn dict_only_call_reuses_result_across_realm_random_store_but_not_raw_store() {
    let input = trace(
        "k K004 ptr KPTR 0x1000\nk K006 ptr KPTR 0x2000\nk K008 i64 KI64 8\nk K010 i64 KI64 19\n",
        "0002 val SLOAD #0 #0
0003 val SLOAD #1 #0
0004 val SLOAD #2 #0
0005 nil CARG 0003 0004
0006 nil CARG 0002 0005
0007 val CALLL 0006 call:global_lookup
0008 ptr FREF K004 realm.random_state
0009 ptr ADD 0008 K008
0010 nil XSTORE 0008 K010
0011 nil XSTORE 0009 K010
0012 val CALLL 0006 call:global_lookup
0013 nil XSTORE K006 K008
0014 nil XSTORE 0008 K010
0015 val CALLL 0006 call:global_lookup
",
    );
    let input = parse(&input).expect("well-formed IR");
    let (_, map) = replay_mapped(&input, OptFlags::ALL);
    let result = |i| map[&(crate::ir::REF_BIAS + i)];
    assert_eq!(result(12), result(7), "the realm's state cannot change global lookup");
    assert_ne!(result(15), result(12), "the unknown raw write may change global lookup");
}

#[test]
fn call_arguments_cse_to_the_earlier_cell() {
    let consts = "k K004 i64 KI64 1
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 nil CARG 0003 K004
0005 i64 CALLN 0004 call:7
0006 nil CARG 0003 K004
0007 i64 CALLN 0006 call:7
0008 i64 CALLN 0006 call:8
",
    );
    let expected = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 nil CARG 0003 K004
0005 i64 CALLN 0004 call:7
0006 i64 CALLN 0004 call:8
",
    );
    check(&input, &expected);
}

#[test]
fn item_addresses_stay_arefs() {
    let consts = "k K004 i64 KI64 0
";
    let input = trace(
        consts,
        "0002 > tuple SLOAD #0 #0x1
0003 ptr FREF 0002 tuple.item0
0004 ptr AREF 0003 K004
0005 val ALOAD 0004
0006 ptr AREF 0003 K004
",
    );
    let expected = trace(
        consts,
        "0002 > tuple SLOAD #0 #0x1
0003 ptr FREF 0002 tuple.item0
0004 ptr AREF 0003 K004
0005 val ALOAD 0004
",
    );
    check(&input, &expected);
}

#[test]
fn pass_switches() {
    let consts = "k K004 int KINT 0
";
    let input = trace(
        consts,
        "0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 > int ADDOV 0002 K004
",
    );
    check_with(&input, &input, OptFlags::NONE);
    check_with(
        &input,
        &trace(
            consts,
            "0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
",
        ),
        OptFlags::CSE,
    );
    let folded = trace(consts, "0002 > int SLOAD #0 #0x1\n");
    check_with(&input, &folded, OptFlags::FOLD);
    check(&input, &folded);
}

#[test]
fn every_rule_names_a_handler_and_keys_are_well_formed() {
    for rule in super::fold::RULES {
        assert!(!rule.name.is_empty());
        assert!(
            !matches!(rule.left, super::fold::Pat::Lit(_))
                && !matches!(rule.right, super::fold::Pat::Lit(_)),
            "{rule:?}"
        );
    }
}

// ── differential tests ─────────────────────────────────────────────────────────────────────

/// A xorshift generator with a fixed seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// Memory as a word map; traces here only read the frame.
#[derive(Default)]
struct Memory {
    words: HashMap<u64, u64>,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        let word = self.words.get(&addr).copied().unwrap_or(0);
        match width {
            Width::W8 => word & 0xff,
            Width::W16 => word & 0xffff,
            Width::W32 => word & 0xffff_ffff,
            Width::W64 => word,
        }
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.words.insert(addr, bits);
    }

    fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        0x40_0000
    }

    fn call(&mut self, _id: CallId, _args: &[u64]) -> u64 {
        0
    }

    fn step(&mut self, _pc: u32) {}

    fn barrier(&mut self, _owner: u64) {}
}

const FRAME: u64 = 0x1000;
const THREAD: u64 = 0x8000;

const INTS: [i64; 16] = [
    0,
    1,
    -1,
    2,
    3,
    7,
    -7,
    100,
    46,
    63,
    1 << 23,
    -(1 << 30),
    Value::INT_MAX,
    Value::INT_MIN,
    Value::INT_MAX - 1,
    Value::INT_MIN + 1,
];

const FLOATS: [f64; 16] = [
    0.0,
    -0.0,
    1.0,
    -1.5,
    2.0,
    0.5,
    4.0,
    2.5,
    3.0,
    1e300,
    -1e-300,
    1e18,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    4_503_599_627_370_497.0,
];

const I64S: [i64; 12] = [
    0,
    1,
    -1,
    3,
    12,
    -12,
    63,
    64,
    65,
    1 << 40,
    i64::MAX,
    i64::MIN,
];

/// The program generator's state: the trace and the values of each type built so far.
struct Gen {
    rng: Rng,
    buf: IrBuf,
    ints: Vec<IrRef>,
    flts: Vec<IrRef>,
    i64s: Vec<IrRef>,
    vals: Vec<IrRef>,
    pc: u32,
}

/// Slots of the frame the programs load: int, int, flt, val.
const LOADED_SLOTS: u32 = 4;

impl Gen {
    fn new(seed: u64) -> Self {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let mut ints = Vec::new();
        let mut flts = Vec::new();
        let mut i64s = Vec::new();
        let mut vals = Vec::new();
        let mut rng = Rng(seed | 1);
        for _ in 0..3 {
            ints.push(buf.kint(rng.pick(&INTS)).expect("room"));
            flts.push(buf.kflt(rng.pick(&FLOATS)).expect("room"));
            i64s.push(buf.ki64(rng.pick(&I64S)).expect("room"));
        }
        let boxed = Value::int(5).expect("immediate").to_bits();
        vals.push(buf.kval(boxed).expect("room"));
        vals.push(buf.kval(Value::NONE.to_bits()).expect("room"));
        Self {
            rng,
            buf,
            ints,
            flts,
            i64s,
            vals,
            pc: 1,
        }
    }

    /// A snapshot of a few boxable values in slots above the loaded ones.
    fn snapshot(&mut self) {
        let mut entries = Vec::new();
        for slot in 0..3 {
            let pool = match self.rng.below(3) {
                0 => &self.ints,
                1 => &self.flts,
                _ => &self.vals,
            };
            let value = pool[self.rng.below(pool.len())];
            entries.push(SnapEntry::new(LOADED_SLOTS + slot, value, 0));
        }
        self.buf
            .snapshot(self.pc, 16, 0, 0, &entries)
            .expect("room");
        self.pc += 1;
    }

    /// A guard with its snapshot.
    fn guard(&mut self, op: IrOp, t: IrType, a: IrRef, b: u16) -> IrRef {
        self.snapshot();
        self.buf.emit(op, t.guarded(), a.0, b).expect("room")
    }

    /// A plain instruction.
    fn plain(&mut self, op: IrOp, t: IrType, a: IrRef, b: u16) -> IrRef {
        self.buf.emit(op, t, a.0, b).expect("room")
    }

    fn int(&mut self) -> IrRef {
        let pool = &self.ints;
        pool[self.rng.below(pool.len())]
    }

    fn flt(&mut self) -> IrRef {
        let pool = &self.flts;
        pool[self.rng.below(pool.len())]
    }

    fn i64(&mut self) -> IrRef {
        let pool = &self.i64s;
        pool[self.rng.below(pool.len())]
    }

    fn val(&mut self) -> IrRef {
        let pool = &self.vals;
        pool[self.rng.below(pool.len())]
    }

    /// The slot loads, then `steps` random instructions, then the final snapshot.
    fn program(mut self, steps: usize) -> IrBuf {
        let a = self.guard(IrOp::SLOAD, IrType::INT, IrRef(0), SLOAD_TYPECHECK);
        let b = self.guard(IrOp::SLOAD, IrType::INT, IrRef(1), SLOAD_TYPECHECK);
        let c = self.guard(IrOp::SLOAD, IrType::FLT, IrRef(2), SLOAD_TYPECHECK);
        let d = self.plain(IrOp::SLOAD, IrType::VAL, IrRef(3), 0);
        self.ints.extend([a, b]);
        self.flts.push(c);
        self.vals.push(d);
        for _ in 0..steps {
            self.step();
        }
        let mut entries = Vec::new();
        let finals = [self.int(), self.flt(), self.val(), self.int(), self.flt()];
        for (slot, value) in finals.into_iter().enumerate() {
            entries.push(SnapEntry::new(LOADED_SLOTS + slot as u32, value, 0));
        }
        self.buf.snapshot(9999, 16, 0, 0, &entries).expect("room");
        self.buf
    }

    /// One random instruction.
    fn step(&mut self) {
        let int = IrType::INT;
        let flt = IrType::FLT;
        let i64 = IrType::I64;
        match self.rng.below(13) {
            0 => {
                let op = self.rng.pick(&[
                    IrOp::ADDOV,
                    IrOp::SUBOV,
                    IrOp::MULOV,
                    IrOp::FLOORDIV,
                    IrOp::MOD,
                ]);
                let (x, y) = (self.int(), self.int());
                let r = self.guard(op, int, x, y.0);
                self.ints.push(r);
            }
            1 => {
                let op = self.rng.pick(&[
                    IrOp::BAND,
                    IrOp::BOR,
                    IrOp::BXOR,
                    IrOp::MIN,
                    IrOp::MAX,
                    IrOp::ADD,
                    IrOp::SUB,
                ]);
                let (x, y) = (self.int(), self.int());
                // Unchecked int `ADD`/`SUB` are only emitted when they cannot overflow: keep
                // them to values that are small.
                if matches!(op, IrOp::ADD | IrOp::SUB) {
                    let small = self.buf.kint(self.rng.pick(&[0, 1, -1, 5])).expect("room");
                    let r = self.plain(op, int, small, small.0);
                    self.ints.push(r);
                    return;
                }
                let r = self.plain(op, int, x, y.0);
                self.ints.push(r);
            }
            2 => {
                let x = self.int();
                let r = match self.rng.below(3) {
                    0 => self.guard(IrOp::NEG, int, x, 0),
                    1 => self.guard(IrOp::ABS, int, x, 0),
                    _ => self.plain(IrOp::BNOT, int, x, 0),
                };
                self.ints.push(r);
            }
            3 => {
                let op = self.rng.pick(&[IrOp::PSHL, IrOp::PSAR]);
                let (x, count) = (self.int(), self.i64());
                let r = self.guard(op, int, x, count.0);
                self.ints.push(r);
            }
            4 => {
                let op = self.rng.pick(&[
                    IrOp::ADD,
                    IrOp::SUB,
                    IrOp::MUL,
                    IrOp::DIV,
                    IrOp::MIN,
                    IrOp::MAX,
                    IrOp::MULERR,
                ]);
                let (x, y) = (self.flt(), self.flt());
                let r = self.plain(op, flt, x, y.0);
                self.flts.push(r);
            }
            5 => {
                let x = self.flt();
                let r = match self.rng.below(3) {
                    0 => self.plain(IrOp::NEG, flt, x, 0),
                    1 => self.plain(IrOp::ABS, flt, x, 0),
                    _ => {
                        let function = self.rng.below(usize::from(FPM_SQRT) + 1) as u16;
                        self.plain(IrOp::FPMATH, flt, x, function)
                    }
                };
                self.flts.push(r);
            }
            6 => match self.rng.below(5) {
                0 => {
                    let x = self.int();
                    let r = self.plain(IrOp::CONV, flt, x, conv_mode(int, flt));
                    self.flts.push(r);
                }
                1 => {
                    let x = self.int();
                    let r = self.plain(IrOp::CONV, i64, x, conv_mode(int, i64));
                    self.i64s.push(r);
                }
                2 => {
                    let x = self.i64();
                    let r = self.guard(IrOp::CONV, int, x, conv_mode(i64, int));
                    self.ints.push(r);
                }
                3 => {
                    let x = self.flt();
                    let r = self.guard(IrOp::CONV, int, x, conv_mode(flt, int));
                    self.ints.push(r);
                }
                _ => {
                    let x = self.i64();
                    let r = self.plain(IrOp::CONV, flt, x, conv_mode(i64, flt));
                    self.flts.push(r);
                }
            },
            7 => {
                let op = self.rng.pick(&[
                    IrOp::ADD,
                    IrOp::SUB,
                    IrOp::MUL,
                    IrOp::BAND,
                    IrOp::BOR,
                    IrOp::BXOR,
                    IrOp::BSHL,
                    IrOp::BSHR,
                    IrOp::BSAR,
                    IrOp::MIN,
                    IrOp::MAX,
                    IrOp::NEG,
                    IrOp::BNOT,
                ]);
                let x = self.i64();
                let y = if matches!(op, IrOp::NEG | IrOp::BNOT) {
                    0
                } else {
                    self.i64().0
                };
                let r = self.plain(op, i64, x, y);
                self.i64s.push(r);
            }
            8 => {
                let x = if self.rng.below(2) == 0 {
                    self.int()
                } else {
                    self.flt()
                };
                let r = self.plain(IrOp::BOX, IrType::VAL, x, 0);
                self.vals.push(r);
            }
            9 => {
                let x = self.val();
                if self.rng.below(2) == 0 {
                    let ints = if self.rng.below(2) == 0 {
                        UNBOX_INTS
                    } else {
                        0
                    };
                    let r = self.guard(IrOp::UNBOX, int, x, ints);
                    self.ints.push(r);
                } else {
                    let r = self.guard(IrOp::UNBOX, flt, x, 0);
                    self.flts.push(r);
                }
            }
            10 => {
                let all = [
                    IrOp::LT,
                    IrOp::GE,
                    IrOp::LE,
                    IrOp::GT,
                    IrOp::ULT,
                    IrOp::UGE,
                    IrOp::ULE,
                    IrOp::UGT,
                    IrOp::EQ,
                    IrOp::NE,
                ];
                let op = self.rng.pick(&all);
                let (x, y) = match self.rng.below(4) {
                    0 => (self.int(), self.int()),
                    1 => (self.flt(), self.flt()),
                    2 => (self.i64(), self.i64()),
                    _ => {
                        let op = self.rng.pick(&[IrOp::EQ, IrOp::NE]);
                        let (x, y) = (self.val(), self.val());
                        self.guard(op, IrType::NIL, x, y.0);
                        return;
                    }
                };
                self.guard(op, IrType::NIL, x, y.0);
            }
            11 => {
                let (len, index) = (self.i64(), self.i64());
                self.guard(IrOp::ABC, IrType::NIL, len, index.0);
            }
            _ => {
                // Repeat an earlier instruction shape so CSE has work.
                let (x, y) = (self.int(), self.int());
                let r = self.guard(IrOp::ADDOV, int, x, y.0);
                let again = self.guard(IrOp::ADDOV, int, x, y.0);
                self.ints.extend([r, again]);
            }
        }
    }
}

/// What a run produced, minus the snapshot number (folding may merge snapshots that cover
/// no instruction any more; the resume pc identifies the exit).
fn summary(outcome: &Outcome) -> (interp::ExitKind, u32, Vec<(u32, u64)>, u64) {
    let Outcome::Exit(Exit {
        kind,
        pc,
        slots,
        iterations,
        ..
    }) = outcome
    else {
        panic!("straight-line programs exit");
    };
    let values = slots.iter().map(|slot| (slot.slot, slot.bits)).collect();
    (*kind, *pc, values, *iterations)
}

/// Runs `buf` on a frame holding `frame`.
fn run(buf: &IrBuf, frame: &[u64]) -> Outcome {
    let mut memory = Memory::default();
    for (index, bits) in frame.iter().enumerate() {
        memory.store(FRAME + 8 * index as u64, Width::W64, *bits);
    }
    let config = Config {
        base: FRAME,
        th: THREAD,
        max_iterations: 10,
    };
    interp::run(buf, &mut memory, &config)
        .unwrap_or_else(|error| panic!("interpreter: {error}\n{}", dump(buf)))
}

#[test]
fn a_presence_check_after_a_bitmap_write_can_exit() {
    use objects::list;

    let owner = 0x30_0000u64;
    let items = 0x40_0000u64;
    let capacity = 128u64;
    let bitmap_word = items + (capacity + list::BITMAP_PAST_CAP as u64 + 1) * 8;
    let input = parse(&format!("{HEADER}k K004 i64 KI64 65
k K006 ptr KPTR {bitmap_word:#x}
k K008 i64 KI64 2
k K010 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 10 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > list SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil LPRESENT 0002 K004
0005 nil XSTORE K006 K008
snap 1 ins 0006 pc 20 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0006 > nil LPRESENT 0002 K004
snap 2 ins 0007 pc 30 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0007 > nil EQ 0003 K010
")).expect("two guards separated by a bitmap store");
    let mut memory = Memory::default();
    let boxed = Value::heap(abi::Kind::List, core::ptr::without_provenance_mut::<u8>(owner as usize));
    memory.store(FRAME, Width::W64, boxed.to_bits());
    // An int so the fallback guard can exit at pc 30 if the bitmap check disappears.
    memory.store(FRAME + 8, Width::W64, Value::int(1).expect("int").to_bits());
    memory.store(owner + u64::from(Field::HdrAux.offset()), Width::W32, u64::from(list::JS_HOLES));
    memory.store(owner + u64::from(Field::ListCap.offset()), Width::W64, capacity);
    memory.store(owner + u64::from(Field::ListItems.offset()), Width::W64, items);
    let config = Config { base: FRAME, th: THREAD, max_iterations: 10 };
    let folded = replay(&input, OptFlags::ALL);
    let result = interp::run(&folded, &mut memory, &config).expect("guard exit");
    assert_eq!(summary(&result).1, 20, "store made the already checked element a hole");
}

/// A random frame for the loaded slots.
fn frame(rng: &mut Rng) -> Vec<u64> {
    let int = |rng: &mut Rng| Value::int(rng.pick(&INTS)).expect("immediate").to_bits();
    let val = match rng.below(4) {
        0 => Value::int(5).expect("immediate").to_bits(),
        1 => Value::NONE.to_bits(),
        2 => Value::TRUE.to_bits(),
        _ => Value::from_f64(1.5).to_bits(),
    };
    vec![
        int(rng),
        int(rng),
        Value::from_f64(rng.pick(&FLOATS)).to_bits(),
        val,
    ]
}

/// Generates programs from `seeds` and checks that every pass configuration exits where the
/// unoptimised program exits, with the same values.
fn differential(seeds: core::ops::Range<u64>, flags: &[OptFlags]) {
    for seed in seeds {
        let program = Gen::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)).program(24);
        let mut rng = Rng(seed ^ 0xdead_beef);
        let optimised: Vec<(IrBuf, IrBuf)> = flags
            .iter()
            .map(|flags| {
                let (folded, map) = replay_mapped(&program, *flags);
                (widened(&program, &folded, &map), folded)
            })
            .collect();
        for _ in 0..4 {
            let slots = frame(&mut rng);
            for (flags, (reference, folded)) in flags.iter().zip(&optimised) {
                let expected = summary(&run(reference, &slots));
                let got = summary(&run(folded, &slots));
                assert_eq!(
                    got,
                    expected,
                    "seed {seed} flags {flags:?} frame {slots:x?}\n--- program:\n{}\n--- optimised:\n{}",
                    dump(&program),
                    dump(folded)
                );
            }
        }
    }
}

#[test]
fn differential_every_pass() {
    differential(0..400, &[OptFlags::ALL]);
}

#[test]
fn differential_single_passes() {
    differential(
        400..600,
        &[
            OptFlags::FOLD,
            OptFlags::CSE,
            OptFlags::NONE,
            OptFlags::ALL.without(OptFlags::ABC),
        ],
    );
}

/// A `bool` select of two sign tests of one float, `c ? x <= 0 : 0 <= x` (either order, or
/// `<` for both), tests the sign of the selected `-x` or `x` once; mixed predicates and ints
/// (whose negation overflows) keep their compares.
const SIGN_SELECTS: &str = "k K004 flt KFLT 0x0
k K006 flt KFLT 0x8000000000000000
k K008 int KINT 0
";

fn sign_selects() -> String {
    trace(
        SIGN_SELECTS,
        "0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 bool CMPLT 0003 K004
0006 bool CMPLE 0002 K004
0007 bool CMPLE K004 0002
0008 nil CARG 0006 0007
0009 bool SELECT 0005 0008
0010 bool CMPLT K006 0002
0011 bool CMPLT 0002 K006
0012 nil CARG 0010 0011
0013 bool SELECT 0005 0012
0014 nil CARG 0006 0010
0015 bool SELECT 0005 0014
0016 bool CMPLE 0004 K008
0017 bool CMPLE K008 0004
0018 nil CARG 0016 0017
0019 bool SELECT 0005 0018
snap 0 ins 0020 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0009 5:0013 6:0015 7:0019 ]
",
    )
}

#[test]
fn selected_sign_tests_compare_once() {
    let expected = trace(
        SIGN_SELECTS,
        "0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 bool CMPLT 0003 K004
0006 bool CMPLE 0002 K004
0007 bool CMPLE K004 0002
0008 nil CARG 0006 0007
0009 flt NEG 0002
0010 nil CARG 0009 0002
0011 flt SELECT 0005 0010
0012 bool CMPLE K004 0011
0013 bool CMPLT K006 0002
0014 bool CMPLT 0002 K006
0015 nil CARG 0013 0014
0016 nil CARG 0002 0009
0017 flt SELECT 0005 0016
0018 bool CMPLT K006 0017
0019 nil CARG 0006 0013
0020 bool SELECT 0005 0019
0021 bool CMPLE 0004 K008
0022 bool CMPLE K008 0004
0023 nil CARG 0021 0022
0024 bool SELECT 0005 0023
snap 0 ins 0025 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0012 5:0018 6:0020 7:0024 ]
",
    );
    check(&sign_selects(), &expected);
    // NaN fails every sign test, both zeros pass `<=` and fail `<`, on either side.
    let program = parse(&sign_selects()).expect("parses");
    let folded = replay(&program, OptFlags::ALL);
    for x in [f64::NAN, -f64::NAN, 0.0, -0.0, 2.5, -2.5, f64::INFINITY, f64::NEG_INFINITY] {
        for y in [-1.0, 1.0, f64::NAN] {
            let frame = [Value::from_f64(x).to_bits(), Value::from_f64(y).to_bits(), Value::int(0).expect("int").to_bits()];
            assert_eq!(summary(&run(&folded, &frame)), summary(&run(&program, &frame)), "x {x} y {y}");
        }
    }
}
