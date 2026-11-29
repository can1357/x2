//! One unsigned comparison for a group of fixed-view accesses in a straight block.
//! Only their bounds checks move. Every guest write, including the individual index
//! temporaries, is still performed at the original instruction and in original order.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    path: usize,
    array: usize,
    root: usize,
    version: usize,
    shift: u32,
}

#[derive(Clone, Copy)]
struct Access {
    key: Key,
    block: usize,
    head: usize,
    mem: usize,
    offset: i64,
}

fn immediate(a: Arg, b: Arg) -> Option<(usize, i32)> {
    match (a, b) {
        (Arg::R(r), Arg::K(k)) | (Arg::K(k), Arg::R(r)) => Some((r, k)),
        _ => None,
    }
}

/// Recognize the *original*, adjacent chain: root [* positive power of 2] [+ offset].
/// An alternate entry, unsupported expression, or possibly narrowing/overflowing ALU
/// ends recognition; its result can still serve as a new root at a later instruction.
fn access(
    p: &Plan,
    targets: &[u8],
    head: usize,
    path: usize,
    block: usize,
    versions: &[usize],
) -> Option<Access> {
    let mut i = head;
    let next = |i: usize| {
        let at = p.ops.get(i)?;
        let j = i + 1;
        (p.ops.get(j)?.pc == at.next && targets[j] == 0).then_some(j)
    };
    let mut root = None;
    let mut term = None;
    let mut shift = 0;
    let mut offset = 0;
    let width = |s| if s < p.locals { 32 } else { 47 };
    if let Inst::Alu(dst, JsArith::Mul, left, right) = p.ops[i].ins {
        let (r, k) = immediate(left, right)?;
        if k <= 0 || !(k as u32).is_power_of_two() {
            return None;
        }
        shift = k.trailing_zeros();
        if width(r) + shift > width(dst) {
            return None;
        }
        root = Some(r);
        term = Some(dst);
        i = next(i)?;
    }
    if let Inst::Alu(dst, op @ (JsArith::Add | JsArith::Sub), left, right) = p.ops[i].ins {
        let (r, bias) = if op == JsArith::Sub {
            let (Arg::R(r), Arg::K(k)) = (left, right) else {
                return None;
            };
            (r, -i64::from(k))
        } else {
            let (r, k) = immediate(left, right)?;
            (r, i64::from(k))
        };
        if term.is_some_and(|s| r != s) {
            return None;
        }
        let src = *root.get_or_insert(r);
        let radius = 1_i64 << (width(src) - 1);
        let limit = 1_i64 << (width(dst) - 1);
        if ((-radius) << shift) + bias < -limit || ((radius - 1) << shift) + bias >= limit {
            return None;
        }
        offset = bias;
        term = Some(dst);
        i = next(i)?;
    }
    let (Inst::Load(_, array, Arg::R(r)) | Inst::Store(array, Arg::R(r), _)) = p.ops[i].ins else {
        return None;
    };
    if term.is_some_and(|s| s != r) {
        return None;
    }
    let root = root.unwrap_or(r);
    Some(Access {
        key: Key {
            path,
            array,
            root,
            version: versions[root],
            shift,
        },
        block,
        head,
        mem: i,
        offset,
    })
}

/// The regular emitter's add_const accepts only 24-bit magnitudes. Subscript
/// constants may be any i32, including the positive bias produced by `-i32::MIN`.
fn adjust(a: &mut Asm, dst: Gpr, src: Gpr, delta: i64) {
    if delta.unsigned_abs() < 1 << 24 {
        a.add_const(dst, src, delta);
    } else {
        a.imm(X3, delta as u64);
        a.put(a::add_shifted(AddSub::Add, X, dst, src, X3, Shift::Lsl, 0));
    }
}

#[derive(Clone, Copy)]
enum Saved {
    Reg(Gpr),
    LengthWord(usize),
}

struct Bound {
    array: usize,
    bias: i64,
    cached: Option<Saved>,
}

impl Bound {
    fn emit(&self, a: &mut Asm, h: &Homes, slots: usize, dst: Gpr) -> Gpr {
        let len = h.load(a, slots + self.array, X1);
        if self.bias == 0 {
            return len;
        }
        if self.bias > 0 {
            // A bound Int32 view has at most usize::MAX/4 elements, so adding at
            // most i32::MAX to its length cannot wrap on AArch64.
            adjust(a, dst, len, self.bias);
        } else {
            let k = -self.bias;
            if k <= 4095 {
                a.put(a::add_imm(AddSub::Subs, X, dst, len, k as u32, false));
            } else {
                a.imm(X3, k as u64);
                a.put(a::add_shifted(AddSub::Subs, X, dst, len, X3, Shift::Lsl, 0));
            }
            a.put(a::cond_select(
                CondSel::Csel,
                X,
                dst,
                dst,
                Gpr::ZR,
                Cond::Hs,
            ));
        }
        dst
    }
}

#[derive(Clone, Copy)]
struct Guard {
    root: usize,
    offset: i64,
    shift: u32,
    bound: usize,
}

pub(super) struct Spans {
    guards: Vec<Option<Guard>>,
    covered: Vec<bool>,
    bounds: Vec<Bound>,
}

impl Spans {
    pub(super) fn new(p: &Plan, targets: &[u8], needs_check: impl Fn(usize) -> bool) -> Self {
        let mut accesses = Vec::new();
        let mut versions = [0; 64];
        let mut block = 0;
        let mut path = 0;
        let mut i = 0;
        while i < p.ops.len() {
            if i == 0
                || targets[i] != 0
                || p.ops[i - 1].next != p.ops[i].pc
                || matches!(p.ops[i - 1].ins, Inst::Jump(_) | Inst::Exit)
            {
                path = i;
            }
            if i == path || matches!(p.ops[i - 1].ins, Inst::Branch(..)) {
                block = i;
            }
            let start = i;
            if let Some(hit) = access(p, targets, i, path, block, &versions) {
                i = hit.mem;
                if needs_check(i) {
                    accesses.push(hit);
                }
            }
            for at in &p.ops[start..=i] {
                for s in bits(at.ins.uses().1) {
                    versions[s] = at.pc + 1;
                }
            }
            i += 1;
        }
        accesses.sort_unstable_by_key(|a| (a.key, a.head));
        let mut out = Self {
            guards: vec![None; p.ops.len()],
            covered: vec![false; p.ops.len()],
            bounds: Vec::new(),
        };
        for path in accesses.chunk_by(|l, r| l.key == r.key) {
            let mut proven = (i64::MAX, i64::MIN);
            for group in path.chunk_by(|l, r| l.block == r.block) {
                // The conditional fallthrough has no other predecessor. Retain facts
                // already checked on its incoming path, but never widen an earlier
                // guard with a subscript from the other side of the branch.
                let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                let mut first = None;
                let mut count = 0;
                for site in group {
                    if (proven.0..=proven.1).contains(&site.offset) {
                        out.covered[site.mem] = true;
                    } else {
                        first.get_or_insert(site);
                        lo = lo.min(site.offset);
                        hi = hi.max(site.offset);
                        count += 1;
                    }
                }
                proven = (proven.0.min(lo), proven.1.max(hi));
                if count < 2 {
                    continue;
                }
                let first = first.expect("nonempty span");
                let key = first.key;
                // For step=2^shift, x = root + floor(lo/step) is nonnegative iff the
                // lowest index is. The upper constraint is x < ceil((len-high)/step),
                // where high is relative to the same origin. Clamp negative limits to
                // zero. One unsigned compare then rejects either out-of-range end.
                let step = 1_i64 << key.shift;
                let off = lo.div_euclid(step);
                let bias = step - 1 - (hi - off * step);
                let bound = out
                    .bounds
                    .iter()
                    .position(|b| b.array == key.array && b.bias == bias)
                    .unwrap_or_else(|| {
                        out.bounds.push(Bound {
                            array: key.array,
                            bias,
                            cached: None,
                        });
                        out.bounds.len() - 1
                    });
                out.guards[first.head] = Some(Guard {
                    root: key.root,
                    offset: off,
                    shift: key.shift,
                    bound,
                });
                for a in group {
                    out.covered[a.mem] = true;
                }
            }
        }
        out
    }

    /// View lengths are immutable until the next poll. After using spare registers,
    /// expensive limits can occupy the otherwise unused length word of a non-view slot.
    /// These words are initialized *here* at every entry into either native version.
    pub(super) fn prepare(mut self, a: &mut Asm, h: &Homes, p: &Plan) -> Self {
        let regs = (4..=15)
            .map(reg)
            .chain(BORROWED.into_iter().flat_map(|(a, b)| [a, b]));
        let mut free = regs.filter(|r| !h.0.contains(&Some(*r)));
        let mut words = (0..p.slots)
            .filter(|s| p.arrays & (1 << s) == 0)
            .map(|s| p.slots + s);
        for b in self.bounds.iter_mut().filter(|b| b.bias != 0) {
            if let Some(r) = free.next() {
                b.cached = Some(Saved::Reg(b.emit(a, h, p.slots, r)));
            } else if (b.bias < 0 || h.0[p.slots + b.array].is_none())
                && let Some(w) = words.next()
            {
                let value = b.emit(a, h, p.slots, X2);
                a.str(value, Gpr::SP, (w * 8) as i64);
                b.cached = Some(Saved::LengthWord(w));
            }
        }
        self
    }

    pub(super) fn covered(&self, i: usize) -> bool {
        self.covered[i]
    }

    pub(super) fn emit_guard(&self, a: &mut Asm, h: &Homes, p: &Plan, i: usize, fail: Label) {
        let Some(g) = self.guards[i] else {
            return;
        };
        let b = &self.bounds[g.bound];
        let len = match b.cached {
            Some(Saved::Reg(r)) => r,
            Some(Saved::LengthWord(w)) => {
                a.ldr(X2, Gpr::SP, (w * 8) as i64);
                X2
            }
            None => b.emit(a, h, p.slots, X2),
        };
        let mut x = h.load(a, g.root, X0);
        if g.offset != 0 {
            adjust(a, X0, x, g.offset);
            x = X0;
        }
        a.put(a::cmp(X, x, len, Shift::Lsr, g.shift));
        a.b_cond(Cond::Hs, fail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Arg::{K, R};
    use Inst::*;

    fn make(ins: &[Inst]) -> Plan {
        Plan {
            ops: ins
                .iter()
                .enumerate()
                .map(|(pc, &ins)| At {
                    pc,
                    next: pc + 1,
                    ins,
                })
                .collect(),
            arrays: 3,
            inputs: 0,
            writes: 0,
            slots: 10,
            locals: 6,
        }
    }

    fn spans(p: &Plan) -> Spans {
        Spans::new(p, &diamond::targets(&p.ops), |_| true)
    }

    #[test]
    fn interleaved_views_stores_and_overlapping_intervals_keep_their_own_extents() {
        let p = make(&[
            Alu(6, JsArith::Mul, R(2), K(4)),
            Store(0, R(6), R(3)),
            Store(1, R(2), R(4)),
            Alu(7, JsArith::Mul, K(4), R(2)),
            Alu(7, JsArith::Add, R(7), K(4)),
            Load(8, 0, R(7)),
            Alu(6, JsArith::Add, R(2), K(1)),
            Store(1, R(6), R(8)),
        ]);
        let s = spans(&p);
        assert!(s.covered(1) && s.covered(2) && s.covered(5) && s.covered(7));
        for (pc, array, shift) in [(0, 0, 2), (2, 1, 0)] {
            let g = s.guards[pc].unwrap();
            assert_eq!(
                (s.bounds[g.bound].array, s.bounds[g.bound].bias, g.shift),
                (array, -1, shift)
            );
        }
        // In particular, aliasing the actual backing stores does not alias their view lengths,
        // nor permit the load to be replaced by a value from before the store.
        let fast = Spans::new(&p, &diamond::targets(&p.ops), |i| i != 5);
        assert!(!fast.covered(1) && !fast.covered(5));
    }

    #[test]
    fn word_record_pair_shares_one_unsigned_compare_at_the_first_pure_instruction() {
        let p = make(&[
            Alu(6, JsArith::Mul, R(2), K(4)),
            Store(0, R(6), R(3)),
            Alu(7, JsArith::Mul, R(2), K(4)),
            Alu(6, JsArith::Add, R(7), K(4)),
            Store(0, R(6), R(4)),
        ]);
        let mut h = Homes(vec![None; p.slots * 2]);
        h.0[2] = Some(X5);
        h.0[p.slots] = Some(X6);
        let mut a = Asm::new();
        let s = spans(&p).prepare(&mut a, &h, &p);
        let entry = a.hot.len();
        let fail = a.label();
        for i in 0..p.ops.len() {
            s.emit_guard(&mut a, &h, &p, i, fail);
            assert_eq!(s.covered(i), matches!(i, 1 | 4));
        }
        // len' = saturating_sub(len,1), initialized once. The two ordered stores
        // and all temporary definitions remain ordinary emitter operations.
        assert_eq!(a.hot[entry], a::cmp(X, X5, X4, Shift::Lsr, 2).unwrap());
        assert_eq!(a.hot.len() - entry, 2);
        assert!(s.guards[0].is_some());
    }

    #[test]
    fn spilled_extent_is_initialized_before_the_backedge_entry_label() {
        let mut p = make(&[
            Alu(6, JsArith::Mul, R(2), K(4)),
            Store(0, R(6), R(3)),
            Alu(7, JsArith::Mul, R(2), K(4)),
            Alu(6, JsArith::Add, R(7), K(4)),
            Store(0, R(6), R(4)),
        ]);
        p.slots = 24;
        let mut h = Homes(vec![None; 2 * p.slots]);
        for (s, r) in (4..=15)
            .map(reg)
            .chain(BORROWED.into_iter().flat_map(|(a, b)| [a, b]))
            .enumerate()
        {
            h.0[s] = Some(r);
        }
        let mut a = Asm::new();
        let s = spans(&p).prepare(&mut a, &h, &p);
        let entry = a.hot.len();
        let fail = a.label();
        s.emit_guard(&mut a, &h, &p, 0, fail);
        let mut expected = Asm::new();
        // Slots 0 and 1 are bound views. Their descriptors must survive even if
        // they alias; the first available scratch word belongs to scalar slot 2.
        let offset = 8 * (p.slots as i64 + 2);
        expected.str(X2, Gpr::SP, offset);
        expected.ldr(X2, Gpr::SP, offset);
        assert_eq!(a.hot[entry - 1..=entry], expected.hot);
    }

    #[test]
    fn checks_signed_and_short_view_edges_without_overflow_or_underflow() {
        for (mul, lo, hi) in [
            (1, -3, 2),
            (1, i32::MIN, i32::MAX),
            (4, 0, 4),
            (4, -1, 2),
            (4, 1, 2),
            (4, 5, 7),
            (16384, -10, 21),
        ] {
            let p = make(&[
                Alu(6, JsArith::Mul, R(2), K(mul)),
                Alu(6, JsArith::Add, R(6), K(lo)),
                Load(8, 0, R(6)),
                Alu(6, JsArith::Mul, R(2), K(mul)),
                Alu(6, JsArith::Add, R(6), K(hi)),
                Load(8, 0, R(6)),
            ]);
            let s = spans(&p);
            let g = s.guards[0].unwrap();
            let b = &s.bounds[g.bound];
            for len in [
                0_i64,
                1,
                2,
                3,
                4,
                5,
                6,
                7,
                8,
                9,
                31,
                65536,
                i32::MAX.into(),
                1_i64 << 40,
            ] {
                for root in [
                    i64::from(i32::MIN),
                    -4,
                    -2,
                    -1,
                    0,
                    1,
                    2,
                    4,
                    4096,
                    i64::from(i32::MAX),
                ] {
                    let bound = ((len + b.bias).max(0) as u64) >> g.shift;
                    let accept = ((root + g.offset) as u64) < bound;
                    let base = root * i64::from(mul);
                    assert_eq!(
                        accept,
                        base + i64::from(lo) >= 0 && base + i64::from(hi) < len
                    );
                }
            }
        }
    }

    #[test]
    fn refuses_replaced_sources_poll_edges_unknown_indices_and_overflowing_chains() {
        for middle in [
            Load(2, 1, R(3)),
            Clear(1 << 2),
            Copy(2, R(4)),
            Alu(2, JsArith::Add, R(2), K(1)),
            Branch(R(3), K(0), Cond::Eq, 2),
            Jump(2),
        ] {
            let p = make(&[Load(6, 0, R(2)), middle, Store(0, R(2), R(6))]);
            assert!(!spans(&p).covered(2));
        }
        let p = make(&[
            Load(6, 0, R(2)),
            Branch(R(6), K(0), Cond::Eq, 0),
            Store(0, R(2), R(3)),
        ]);
        let s = spans(&p);
        assert!(!s.covered(0) && s.covered(2)); // successful guard before the branch
        let p = make(&[Store(0, R(2), R(4)), Load(6, 0, R(3)), Jump(1)]);
        assert!(!spans(&p).covered(1));
        for (root, dst) in [(7, 6), (2, 4)] {
            let p = make(&[
                Alu(dst, JsArith::Mul, R(root), K(4)),
                Load(8, 0, R(dst)),
                Alu(dst, JsArith::Mul, R(root), K(4)),
                Load(8, 0, R(dst)),
            ]);
            assert!(!spans(&p).covered(1));
        }
        let p = make(&[
            Alu(6, JsArith::Mul, R(2), K(4)),
            Load(8, 0, R(6)),
            Alu(6, JsArith::Mul, R(2), K(4)),
            Load(8, 0, R(6)),
            Jump(3),
        ]);
        assert!(!spans(&p).covered(3));
    }
}
