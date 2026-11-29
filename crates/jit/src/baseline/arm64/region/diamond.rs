//! If-convert a forward diamond with one assignment on each arm. The Plan remains
//! unchanged: binding, snapshots and the ordinary bytecode entries still describe JS.
use super::*;

/// Explicit incoming edges (not layout fallthrough). Also identifies width-fact joins.
/// Two and more have the same meaning: the taken arm has another predecessor.
pub(super) fn targets(ops: &[At]) -> Vec<u8> {
    let mut counts = vec![0u8; ops.len()];
    for at in ops {
        if let Inst::Branch(_, _, _, t) | Inst::Jump(t) = at.ins
            && let Ok(i) = ops.binary_search_by_key(&t, |at| at.pc)
        {
            counts[i] = counts[i].saturating_add(1);
        }
    }
    counts
}

struct Select {
    left: Arg,
    right: Arg,
    cond: Cond,
    dst: usize,
    taken: Arg,
    fall: Arg,
}

fn recognize(ops: &[At], targets: &[u8], i: usize) -> Option<Select> {
    let [branch, fall, skip, taken, join, ..] = &ops[i..] else {
        return None;
    };
    let Inst::Branch(left, right, cond, target) = branch.ins else {
        return None;
    };
    let Inst::Copy(dst, f) = fall.ins else {
        return None;
    };
    let Inst::Copy(other, t) = taken.ins else {
        return None;
    };
    if dst != other
        || target != taken.pc
        || branch.next != fall.pc
        || fall.next != skip.pc
        || skip.next != taken.pc
        || taken.next != join.pc
        || !matches!(skip.ins, Inst::Jump(t) if t == join.pc)
        || targets[i + 1..i + 4] != [0, 0, 1]
    {
        return None;
    }
    // A register needed only on the untaken path need not have a Number (or any
    // initialized Value). Only read operands the original compare had to inspect.
    if (f.reads() | t.reads()) & !(left.reads() | right.reads()) != 0 {
        return None;
    }
    Some(Select {
        left,
        right,
        cond,
        dst,
        taken: t,
        fall: f,
    })
}

pub(super) fn try_emit(
    a: &mut Asm,
    h: &Homes,
    ops: &[At],
    targets: &[u8],
    i: usize,
    widths: &mut [u8],
    locals: usize,
    fail: Label,
) -> bool {
    let Some(Select {
        left,
        right,
        cond,
        dst,
        taken,
        fall,
    }) = recognize(ops, targets, i)
    else {
        return false;
    };
    let l = h.arg(a, left, X0);
    let r = if let Arg::K(k @ 0..=4095) = right {
        a.put(a::cmp_imm(X, l, k as u32, false));
        None
    } else {
        let r = h.arg(a, right, X1);
        a.put(a::cmp(X, l, r, Shift::Lsl, 0));
        Some(r)
    };
    let bits = width(taken, widths).max(width(fall, widths));
    let narrow = dst < locals && bits > 32;
    // In particular, dst can alias either compare operand. Nothing is committed
    // before a failing narrowing guard restarts the original comparison.
    let out = if narrow { X2 } else { h.0[dst].unwrap_or(X2) };
    match (taken, fall) {
        (Arg::K(1), Arg::K(0)) => a.put(a::cset(X, out, cond)),
        (Arg::K(0), Arg::K(1)) => a.put(a::cset(X, out, cond.invert())),
        _ => {
            let mut operand = |v: Arg, tmp| match v {
                Arg::K(0) => Gpr::ZR,
                Arg::R(s) if matches!(left, Arg::R(n) if n == s) => l,
                Arg::R(_) => r.expect("compared register"),
                Arg::K(_) => h.arg(a, v, tmp),
            };
            let t = operand(taken, X2);
            let f = operand(fall, X3);
            a.put(a::cond_select(a::CondSel::Csel, X, out, t, f, cond));
        }
    }
    if narrow {
        guard_width(a, out, 32, fail);
    }
    h.store(a, dst, out);
    widths[dst] = if narrow { 32 } else { bits };
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use Arg::{K, R};

    fn ternary(cond: Cond, dst: usize, fall: Arg, taken: Arg) -> [At; 5] {
        [
            At {
                pc: 0,
                next: 2,
                ins: Inst::Branch(R(0), R(1), cond, 4),
            },
            At {
                pc: 2,
                next: 3,
                ins: Inst::Copy(dst, fall),
            },
            At {
                pc: 3,
                next: 4,
                ins: Inst::Jump(5),
            },
            At {
                pc: 4,
                next: 5,
                ins: Inst::Copy(dst, taken),
            },
            At {
                pc: 5,
                next: 6,
                ins: Inst::Exit,
            },
        ]
    }

    #[test]
    fn selects_taken_on_equal_and_handles_swapped_arms() {
        let h = Homes(vec![Some(X4), Some(X5), Some(X6)]);
        // a < b ? a : b compiled as branch-on-false (GE), then the opposite
        // assignment; strict GT must pick the fall arm on equality instead.
        for (cond, fall, taken, pick) in [
            (
                Cond::Ge,
                R(0),
                R(1),
                a::cond_select(a::CondSel::Csel, X, X6, X5, X4, Cond::Ge),
            ),
            (
                Cond::Ge,
                R(1),
                R(0),
                a::cond_select(a::CondSel::Csel, X, X6, X4, X5, Cond::Ge),
            ),
            (Cond::Gt, K(1), K(0), a::cset(X, X6, Cond::Le)),
            (Cond::Ge, K(0), K(1), a::cset(X, X6, Cond::Ge)),
        ] {
            let ops = ternary(cond, 2, fall, taken);
            let mut asm = Asm::new();
            let fail = asm.label();
            assert!(try_emit(
                &mut asm,
                &h,
                &ops,
                &targets(&ops),
                0,
                &mut [32; 3],
                3,
                fail
            ));
            assert_eq!(
                asm.hot,
                [a::cmp(X, X4, X5, Shift::Lsl, 0).unwrap(), pick.unwrap()]
            );
        }
    }

    #[test]
    fn wide_selected_value_is_checked_before_clobbering_aliased_home() {
        let h = Homes(vec![Some(X4), Some(X5)]);
        let ops = ternary(Cond::Ge, 0, R(0), R(1));
        let mut a = Asm::new();
        let fail = a.label();
        assert!(try_emit(
            &mut a,
            &h,
            &ops,
            &targets(&ops),
            0,
            &mut [32, 47],
            1,
            fail
        ));
        assert_eq!(
            a.hot[1],
            a::cond_select(a::CondSel::Csel, X, X2, X5, X4, Cond::Ge).unwrap()
        );
        assert!(
            matches!(&a.fixups_from(0).collect::<Vec<_>>()[..], [(Section::Hot, pc, Fixup::Label(label))] if *label == fail && *pc + 2 == a.hot.len())
        );
    }

    #[test]
    fn leaves_effects_unknown_operands_and_shared_arms_in_control_flow() {
        let mut ops = ternary(Cond::Gt, 2, R(0), R(1));
        for ins in [
            Inst::Store(0, R(1), K(9)),
            Inst::Exit,
            Inst::Clear(4),
            Inst::Copy(2, R(3)),
        ] {
            ops[3].ins = ins;
            assert!(recognize(&ops, &targets(&ops), 0).is_none());
        }
        ops[3].ins = Inst::Copy(2, R(1));
        for shared in [2, 3, 4] {
            ops[4].ins = Inst::Jump(shared);
            assert!(recognize(&ops, &targets(&ops), 0).is_none());
        }
    }
}
