//! Prove a signed index is inside a bound view. Lower and upper constraints must hold
//! along every path to the access. Upper endpoints are either constants or affine in an
//! unchanged region input; the latter is compared to the actual bound view at entry.

use super::Asm;
use super::emit::Homes;
use super::{Arg, Cond, Gpr, Inst, JsArith, Label, Plan, Shift, X, X0, X1, X2, X3, a, bits};

// Coefficients fit i32 and input values are signed i32: evaluation and offset addition
// fit signed i64. Restrict to positive scales, so transforming an upper bound is monotone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct End {
    /// The input slot (below 64: a region's slots fit a `u64` mask).
    parameter: Option<u8>,
    scale: i32,
    bias: i32,
}
impl End {
    fn k(n: i32) -> Self {
        Self {
            parameter: None,
            scale: 0,
            bias: n,
        }
    }
    fn parameter(slot: usize) -> Self {
        Self {
            parameter: Some(slot as u8),
            scale: 1,
            bias: 0,
        }
    }
    fn shifted(self, delta: i32) -> Option<Self> {
        Some(Self {
            bias: self.bias.checked_add(delta)?,
            ..self
        })
    }
    fn scaled(self, factor: i32) -> Option<Self> {
        (factor > 0).then_some(())?;
        Some(Self {
            parameter: self.parameter,
            scale: self.scale.checked_mul(factor)?,
            bias: self.bias.checked_mul(factor)?,
        })
    }
    fn max(self, other: Self) -> Option<Self> {
        (self.parameter == other.parameter && self.scale == other.scale).then_some(Self {
            bias: self.bias.max(other.bias),
            ..self
        })
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct Fact {
    lower: Option<i64>,
    upper: Option<End>,
    exact: Option<End>,
    lower_inputs: u64,
    upper_inputs: u64,
    upper_stride: bool,
}
impl Fact {
    fn constant(k: i32) -> Self {
        Self {
            lower: Some(i64::from(k)),
            upper: Some(End::k(k)),
            exact: Some(End::k(k)),
            ..Self::default()
        }
    }
    fn shift(self, delta: i32) -> Self {
        Self {
            lower: self.lower.and_then(|v| v.checked_add(i64::from(delta))),
            upper: self.upper.and_then(|v| v.shifted(delta)),
            exact: self.exact.and_then(|v| v.shifted(delta)),
            ..self
        }
    }
    fn scale(self, factor: i32) -> Self {
        Self {
            lower: self.lower.and_then(|v| v.checked_mul(i64::from(factor))),
            upper: self.upper.and_then(|v| v.scaled(factor)),
            exact: self.exact.and_then(|v| v.scaled(factor)),
            ..self
        }
    }
    fn merge(&mut self, other: Self, back: bool) {
        // Widen rather than counting up to a user-supplied limit at compile time.
        self.lower = self
            .lower
            .zip(other.lower)
            .and_then(|(a, b)| (!back || b >= a).then_some(a.min(b)));
        self.upper = self.upper.zip(other.upper).and_then(|(a, b)| {
            let end = a.max(b)?;
            (!back || end == a).then_some(end)
        });
        self.lower_inputs = if self.lower.is_some() {
            self.lower_inputs | other.lower_inputs
        } else {
            0
        };
        self.upper_inputs = if self.upper.is_some() {
            self.upper_inputs | other.upper_inputs
        } else {
            0
        };
        self.upper_stride = self.upper.is_some() && (self.upper_stride || other.upper_stride);
        if self.exact != other.exact {
            self.exact = None;
        }
    }
}

/// If every update of the ascending counter is a multiple of `step`, an entry guard
/// proving `(limit - first) % step == 0` strengthens `i < limit` to `i <= limit-step`.
/// This admits a tight final partial-width subscript only when the stride really fits.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Stride {
    slot: usize,
    limit: usize,
    step: i32,
}
impl Stride {
    fn of(p: &Plan) -> Option<Self> {
        let Inst::Branch(Arg::R(a), Arg::R(b), cond, t) = p.ops.last()?.ins else {
            return None;
        };
        if t != p.header() {
            return None;
        }
        let (slot, limit) = match cond {
            Cond::Lt => (a, b),
            Cond::Gt => (b, a),
            _ => return None,
        };
        if (p.inputs & (1 << slot)) == 0
            || (p.inputs & (1 << limit)) == 0
            || (p.writes & (1 << limit)) != 0
        {
            return None;
        }
        let mut stride = None;
        for at in &p.ops {
            if at.ins.uses().1 & (1 << slot) == 0 {
                continue;
            }
            let delta = match at.ins {
                Inst::Alu(_, JsArith::Add | JsArith::Sub, Arg::R(s), Arg::K(k))
                | Inst::Alu(_, JsArith::Add, Arg::K(k), Arg::R(s))
                    if s == slot =>
                {
                    k.checked_abs()?
                }
                _ => return None,
            };
            if delta < 2 || stride.is_some_and(|n| n != delta) {
                return None;
            }
            stride = Some(delta);
        }
        Some(Self {
            slot,
            limit,
            step: stride?,
        })
    }
    fn guard(self, a: &mut Asm, h: &Homes, exit: Label) {
        let n = h.load(a, self.limit, X0);
        let first = h.load(a, self.slot, X1);
        a.put(a::add_shifted(
            a::AddSub::Sub,
            X,
            X2,
            n,
            first,
            Shift::Lsl,
            0,
        ));
        if self.step.cast_unsigned().is_power_of_two() {
            a.put(a::tst_imm(X, X2, (self.step - 1) as u64));
            a.b_cond(Cond::Ne, exit);
        } else {
            a.imm(X1, self.step as u64);
            a.put(a::data_reg(a::DataReg::Sdiv, X, X0, X2, X1));
            a.put(a::mul3(a::MulOp::Msub, X, X0, X0, X1, X2));
            a.cbz(true, X, X0, exit);
        }
    }
}

/// The facts of the slots the region's instructions name, by slot: the others never leave
/// [`Fact::default`] (nothing writes or reads them), so the dataflow does not carry them.
#[derive(Eq, PartialEq)]
struct State {
    stride: Option<Stride>,
    /// Per slot: its index in `facts` (`u8::MAX`: a slot no instruction names).
    at: [u8; 64],
    facts: Vec<Fact>,
}
impl Clone for State {
    fn clone(&self) -> Self {
        Self { stride: self.stride, at: self.at, facts: self.facts.clone() }
    }
    // The dataflow below copies states into reused buffers: no allocation per edge.
    fn clone_from(&mut self, source: &Self) {
        self.stride = source.stride;
        self.at = source.at;
        self.facts.clone_from(&source.facts);
    }
}
impl State {
    /// An empty state for the slots `named`.
    fn new(stride: Option<Stride>, named: u64) -> Self {
        let mut at = [u8::MAX; 64];
        for (index, slot) in bits(named).enumerate() {
            at[slot] = index as u8;
        }
        Self { stride, at, facts: vec![Fact::default(); named.count_ones() as usize] }
    }
    fn fact(&mut self, slot: usize) -> &mut Fact {
        &mut self.facts[usize::from(self.at[slot])]
    }
    fn index(&self, arg: Arg) -> Fact {
        match arg {
            Arg::K(k) => Fact::constant(k),
            Arg::R(s) => self.facts[usize::from(self.at[s])],
        }
    }
    fn write(&mut self, slot: usize, value: Fact) {
        *self.fact(slot) = value;
    }
    fn step(&mut self, ins: Inst) {
        match ins {
            Inst::Copy(d, a) => self.write(d, self.index(a)),
            Inst::Load(d, ..) => self.write(d, Fact::default()),
            Inst::Clear(set) => {
                for d in bits(set) {
                    self.write(d, Fact::default());
                }
            }
            Inst::Alu(d, op, a, b) => {
                let x = self.index(a);
                let y = self.index(b);
                let slots = |f: Fact| f.exact.filter(|v| v.parameter.is_none()).map(|v| v.bias);
                let result = match (op, slots(x), slots(y)) {
                    (JsArith::Add, _, Some(k)) => x.shift(k),
                    (JsArith::Add, Some(k), _) => y.shift(k),
                    (JsArith::Sub, _, Some(k)) => {
                        k.checked_neg().map_or_else(Fact::default, |k| x.shift(k))
                    }
                    (JsArith::Mul, _, Some(k)) if k > 0 => x.scale(k),
                    (JsArith::Mul, Some(k), _) if k > 0 => y.scale(k),
                    (JsArith::And, _, _) => {
                        // Bitwise operations are ToInt32. Only a known nonnegative signed
                        // i32 mask bounds the result; don't use a 47-bit temporary as one.
                        let mask = [y, x].into_iter().find_map(|f| {
                            let e = f.exact?;
                            if e.parameter.is_none() {
                                return (e.bias >= 0).then_some((e, 0));
                            }
                            (e.scale == 1 && e.bias == 0 && f.lower.is_some_and(|v| v >= 0))
                                .then_some((e, f.lower_inputs))
                        });
                        mask.map_or_else(Fact::default, |(m, deps)| Fact {
                            lower: Some(0),
                            upper: Some(m),
                            lower_inputs: deps,
                            upper_inputs: deps,
                            ..Fact::default()
                        })
                    }
                    _ => Fact::default(),
                };
                self.write(d, result);
            }
            // New boxed or numeric producers cannot inherit a previous value's bounds.
            _ => {
                for d in bits(ins.uses().1) {
                    self.write(d, Fact::default());
                }
            }
        }
    }
    fn lower(&mut self, arg: Arg, low: i64, inputs: u64) {
        let Arg::R(s) = arg else { return };
        let f = self.fact(s);
        if f.lower.is_none_or(|v| {
            low > v || low == v && inputs.count_ones() < f.lower_inputs.count_ones()
        }) {
            f.lower = Some(low);
            f.lower_inputs = inputs;
        }
    }
    fn upper(&mut self, arg: Arg, end: End, inputs: u64, stride: bool) {
        let Arg::R(s) = arg else { return };
        let f = self.fact(s);
        if f.upper.is_some_and(|p| {
            p.parameter == end.parameter
                && p.scale == end.scale
                && (p.bias < end.bias
                    || (p.bias == end.bias && f.upper_inputs.count_ones() <= inputs.count_ones()))
        }) {
            return;
        }
        f.upper = Some(end);
        f.upper_inputs = inputs;
        f.upper_stride = stride;
    }
    /// Refines a signed comparison which has just succeeded. Equalities and inclusive
    /// bounds never inherit a fact from the other (failed) path.
    fn refine(&mut self, a: Arg, b: Arg, cond: Cond) {
        let (left, right, strict) = match cond {
            Cond::Lt => (a, b, 1),
            Cond::Le => (a, b, 0),
            Cond::Gt => (b, a, 1),
            Cond::Ge => (b, a, 0),
            Cond::Eq => {
                self.refine(a, b, Cond::Le);
                self.refine(b, a, Cond::Le);
                return;
            }
            _ => return,
        };
        let l = self.index(left);
        let r = self.index(right);
        if let Some(lo) = l.lower.and_then(|n| n.checked_add(i64::from(strict))) {
            self.lower(right, lo, l.lower_inputs);
        }
        let stride = self.stride.filter(|s| {
            strict == 1 && matches!((left,right),(Arg::R(i),Arg::R(n)) if i==s.slot && n==s.limit)
        });
        if let Some(hi) = r
            .upper
            .and_then(|e| e.shifted(-stride.map_or(strict, |s| s.step)))
        {
            self.upper(left, hi, r.upper_inputs, r.upper_stride || stride.is_some());
        }
    }
    /// Merges the facts `which` (by index) of `other`; returns those that changed.
    fn merge(&mut self, other: &Self, back: bool, which: u64) -> u64 {
        let mut changed = 0;
        for i in bits(which) {
            let (dst, src) = (&mut self.facts[i], other.facts[i]);
            if *dst == src {
                // `merge` of a fact with itself only drops the inputs of a missing bound.
                if dst.lower.is_none() && dst.lower_inputs != 0 {
                    dst.lower_inputs = 0;
                    changed |= 1 << i;
                }
                if dst.upper.is_none() && (dst.upper_inputs != 0 || dst.upper_stride) {
                    dst.upper_inputs = 0;
                    dst.upper_stride = false;
                    changed |= 1 << i;
                }
            } else {
                let old = *dst;
                dst.merge(src, back);
                if *dst != old {
                    changed |= 1 << i;
                }
            }
        }
        changed
    }
    /// The fact index of `arg`'s slot as a mask (none for a constant).
    fn bit(&self, arg: Arg) -> u64 {
        match arg {
            Arg::R(s) => 1 << self.at[s],
            Arg::K(_) => 0,
        }
    }
    /// The facts [`Self::step`] may make differ from an earlier run of `ins`, given those
    /// (`dirty`) which may differ before it.
    fn dirty_after(&self, ins: Inst, dirty: u64) -> u64 {
        let (dst, inputs) = match ins {
            Inst::Copy(d, a) => (d, self.bit(a)),
            Inst::Alu(d, _, a, b) => (d, self.bit(a) | self.bit(b)),
            _ => {
                return bits(ins.uses().1).fold(dirty, |dirty, d| dirty & !(1 << self.at[d]));
            }
        };
        let d = 1u64 << self.at[dst];
        if dirty & inputs != 0 { dirty | d } else { dirty & !d }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Extent {
    array: usize,
    upper: End,
}
/// Preheader conditions and the subscript guards they cover in the original body.
pub(super) struct Bounds {
    checked: Vec<bool>,
    guards: Vec<Extent>,
    nonnegative: u64,
    stride: Option<Stride>,
    entry: Option<(Arg, Arg, Cond)>,
}

pub(super) fn analyze(p: &Plan) -> Bounds {
    use std::collections::VecDeque;
    let mut out = Bounds {
        checked: vec![true; p.ops.len()],
        guards: Vec::new(),
        nonnegative: 0,
        stride: None,
        entry: None,
    };
    // A loop first OSRs at its header after one successful condition. At this entry the
    // condition is not a fact. Specialize only signed nonnegativity of numeric inputs
    // and repeat the original loop condition on every subsequent lap.
    let stride = Stride::of(p);
    let named = p.ops.iter().fold(p.inputs, |named, at| {
        let (reads, writes) = at.ins.uses();
        named | reads | writes
    });
    let mut state = State::new(stride, named);
    for s in bits(p.inputs) {
        let fact = state.fact(s);
        fact.lower = Some(0);
        fact.lower_inputs = 1 << s;
        if p.writes & (1 << s) == 0 {
            let e = End::parameter(s);
            fact.upper = Some(e);
            fact.exact = Some(e);
        }
    }
    // The interpreted latch usually led to this header, but OSR may have come from
    // elsewhere. Recheck the latch relation at pristine entry before using it as an
    // initial fact. The same condition then dominates subsequent iterations.
    if let Some(Inst::Branch(a, b, cond, t)) = p.ops.last().map(|at| at.ins)
        && t == p.header()
        && (a.reads() | b.reads()) & !p.inputs == 0
    {
        state.refine(a, b, cond);
        out.entry = Some((a, b, cond));
    }
    let index = |pc| p.ops.binary_search_by_key(&pc, |at| at.pc).ok();
    // Keep a copy of the slot lattice only at control-flow joins, not at each op.
    let mut cuts = vec![false; p.ops.len() + 1];
    cuts[0] = true;
    cuts[p.ops.len()] = true;
    for (i, at) in p.ops.iter().enumerate() {
        match at.ins {
            Inst::Branch(_, _, _, t) | Inst::Jump(t) => {
                if let Some(j) = index(t) {
                    cuts[j] = true;
                }
                cuts[i + 1] = true;
            }
            Inst::Exit => cuts[i + 1] = true,
            _ => {
                if p.ops.get(i + 1).is_some_and(|next| next.pc != at.next) {
                    cuts[i + 1] = true;
                }
            }
        }
    }
    let starts: Vec<usize> = cuts
        .iter()
        .enumerate()
        .filter_map(|(i, &cut)| cut.then_some(i))
        .collect();
    let blocks = starts.len() - 1;
    // Per block: its successor blocks within the region, by arm.
    let successors: Vec<[Option<usize>; 2]> = (0..blocks)
        .map(|i| {
            let last = &p.ops[starts[i + 1] - 1];
            last.ins.successors(last.next).map(|target| {
                target.and_then(index).and_then(|ix| starts[..blocks].binary_search(&ix).ok())
            })
        })
        .collect();
    let all = u64::MAX.checked_shr(64 - state.facts.len() as u32).unwrap_or(0);
    let mut entries = vec![None; blocks];
    let mut queued = vec![false; blocks];
    entries[0] = Some(state);
    // Merging is idempotent and a merged value stays absorbed, so an edge only merges the
    // facts which may differ from what it last sent (`fresh`: the facts of an entry state
    // changed since its block's last visit; `sent`: per block and arm). Facts copied by a
    // first arrival and not merged since (`raw`) merge regardless: merging them may still
    // normalize them, and the iteration order depends on such changes.
    let mut fresh = vec![0u64; blocks];
    let mut raw = vec![0u64; blocks];
    let mut sent = vec![false; 2 * blocks];
    fresh[0] = all;
    raw[0] = all;
    let mut todo = VecDeque::from([0]);
    let (mut s, mut edge) = (State::new(stride, 0), State::new(stride, 0));
    while let Some(i) = todo.pop_front() {
        queued[i] = false;
        s.clone_from(entries[i].as_ref().expect("reachable region word"));
        let mut dirty = core::mem::take(&mut fresh[i]);
        let block = &p.ops[starts[i]..starts[i + 1]];
        for at in block {
            dirty = s.dirty_after(at.ins, dirty);
            s.step(at.ins);
        }
        let last = block.last().expect("nonempty region block");
        let arms = last.ins.successors(last.next);
        for (arm, target) in successors[i].into_iter().enumerate() {
            let Some(j) = target else {
                continue;
            };
            // The last arm refines the block's state itself; an earlier one a copy.
            let state = if arm == 1 || arms[1].is_none() {
                &mut s
            } else {
                edge.clone_from(&s);
                &mut edge
            };
            let mut dirty = dirty;
            if let Inst::Branch(a, b, cond, _) = last.ins {
                state.refine(a, b, if arm == 0 { cond } else { cond.invert() });
                let both = state.bit(a) | state.bit(b);
                if dirty & both != 0 {
                    dirty |= both;
                }
            }
            if !core::mem::replace(&mut sent[2 * i + arm], true) {
                dirty = all;
            }
            let changed = if let Some(old) = &mut entries[j] {
                let changed = old.merge(state, j <= i, dirty | core::mem::take(&mut raw[j]));
                fresh[j] |= changed;
                changed != 0
            } else {
                entries[j] = Some(state.clone());
                (fresh[j], raw[j]) = (all, all);
                true
            };
            if changed && !queued[j] {
                todo.push_back(j);
                queued[j] = true;
            }
        }
    }
    for (i, st) in entries.into_iter().enumerate() {
        let Some(mut st) = st else { continue };
        for j in starts[i]..starts[i + 1] {
            let ins = p.ops[j].ins;
            if let Inst::Load(_, array, key) | Inst::Store(array, key, _) = ins {
                let f = st.index(key);
                if let Some(upper) = f.upper
                    && f.lower.is_some_and(|n| n >= 0)
                    && (upper.parameter.is_some() || upper.bias >= 0)
                {
                    if let Some(prev) = out.guards.iter_mut().find(|e| {
                        e.array == array
                            && e.upper.parameter == upper.parameter
                            && e.upper.scale == upper.scale
                    }) {
                        prev.upper.bias = prev.upper.bias.max(upper.bias);
                    } else {
                        out.guards.push(Extent { array, upper });
                    }
                    if f.upper_stride {
                        out.stride = stride;
                    }
                    out.checked[j] = false;
                    out.nonnegative |= f.lower_inputs | f.upper_inputs;
                }
            }
            st.step(ins);
        }
    }
    if !out.checked.contains(&false) {
        out.entry = None;
    }
    out
}

impl Bounds {
    pub(super) fn needs_check(&self, i: usize) -> bool {
        self.checked[i]
    }
    pub(super) fn emit_guards(&self, a: &mut Asm, h: &Homes, exit: Label, slots: usize) {
        for s in bits(self.nonnegative) {
            let r = h.load(a, s, X0);
            a.put(a::cmp_imm(X, r, 0, false));
            a.b_cond(Cond::Lt, exit);
        }
        if let Some((l, r, cond)) = self.entry {
            let mut load = |arg: Arg, tmp: Gpr| match arg {
                Arg::R(s) => h.load(a, s, tmp),
                Arg::K(k) => {
                    a.imm(tmp, i64::from(k) as u64);
                    tmp
                }
            };
            let lhs = load(l, X0);
            let rhs = load(r, X1);
            a.put(a::cmp(X, lhs, rhs, Shift::Lsl, 0));
            a.b_cond(cond.invert(), exit);
        }
        if let Some(stride) = self.stride {
            stride.guard(a, h, exit);
        }
        for &Extent { array, upper } in &self.guards {
            let mut value = match upper.parameter.map(usize::from) {
                Some(s) => {
                    let r = h.load(a, s, X0);
                    if upper.scale == 1 {
                        r
                    } else {
                        a.imm(X1, upper.scale as u64);
                        a.put(a::mul(X, X2, r, X1));
                        X2
                    }
                }
                None => {
                    a.imm(X2, 0);
                    X2
                }
            };
            if upper.bias != 0 {
                a.add_const(X2, value, i64::from(upper.bias));
                value = X2;
            }
            let len = h.load(a, slots + array, X3);
            a.put(a::cmp(X, value, len, Shift::Lsl, 0));
            a.b_cond(Cond::Hs, exit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::baseline::arm64::region::At;

    fn plan(ins: &[Inst], inputs: u64) -> Plan {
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
            arrays: 1,
            inputs,
            writes: ins.iter().fold(0, |m, i| m | i.uses().1),
            slots: 8,
            locals: 8,
        }
    }

    #[test]
    fn shifted_counter_needs_entry_extent_and_a_successful_loop_comparison() {
        use Arg::{K, R};
        let ins = [
            Inst::Alu(4, JsArith::Mul, R(1), K(3)),
            Inst::Alu(4, JsArith::Add, R(4), K(2)),
            Inst::Load(5, 0, R(4)),
            Inst::Alu(1, JsArith::Add, R(1), K(1)),
            Inst::Branch(R(1), R(2), Cond::Lt, 0),
        ];
        let p = plan(&ins, 6);
        let b = analyze(&p);
        assert!(!b.needs_check(2));
        assert_eq!(b.guards.len(), 1);
        assert_eq!(
            b.guards[0].upper,
            End {
                parameter: Some(2),
                scale: 3,
                bias: -1
            }
        );
        assert!(b.entry.is_some());
        assert_eq!(b.nonnegative, 2);
        let mut future = ins;
        future[4] = Inst::Jump(0);
        assert!(analyze(&plan(&future, 6)).needs_check(2));
    }

    #[test]
    fn three_word_access_checks_the_initial_stride_and_rejects_counter_resets() {
        use Arg::{K, R};
        let mut ins = [
            Inst::Alu(4, JsArith::Add, R(1), K(2)),
            Inst::Load(5, 0, R(4)),
            Inst::Alu(1, JsArith::Add, R(1), K(3)),
            Inst::Branch(R(1), R(2), Cond::Lt, 0),
        ];
        let b = analyze(&plan(&ins, 6));
        assert!(!b.needs_check(1));
        assert_eq!(b.guards[0].upper.bias, -1);
        assert!(
            b.stride
                .is_some_and(|s| s.slot == 1 && s.limit == 2 && s.step == 3)
        );
        ins[2] = Inst::Alu(1, JsArith::Add, R(3), K(3));
        let b = analyze(&plan(&ins, 14));
        assert!(b.stride.is_none());
    }

    #[test]
    fn lower_or_upper_check_on_only_one_path_cannot_cover_a_subscript() {
        use Arg::{K, R};
        let mut ins = [
            Inst::Load(3, 0, K(0)),
            Inst::Branch(R(3), K(0), Cond::Lt, 7),
            Inst::Branch(R(3), R(2), Cond::Ge, 7),
            Inst::Load(4, 0, R(3)),
            Inst::Jump(0),
            Inst::Exit,
            Inst::Exit,
            Inst::Exit,
        ];
        let b = analyze(&plan(&ins, 4));
        assert!(!b.needs_check(3));
        ins[1] = Inst::Branch(R(3), K(0), Cond::Lt, 3);
        assert!(analyze(&plan(&ins, 4)).needs_check(3));
        ins[1] = Inst::Copy(3, K(-1));
        assert!(analyze(&plan(&ins, 4)).needs_check(3));
    }

    #[test]
    fn mask_covers_aliased_stores_but_not_shifted_masks_or_overflowing_coefficients() {
        use Arg::{K, R};
        let mut ins = [
            Inst::Alu(4, JsArith::And, R(3), R(2)),
            Inst::Store(0, R(4), R(3)),
            Inst::Alu(5, JsArith::Mul, R(2), K(i32::MAX)),
            Inst::Alu(5, JsArith::Mul, R(5), K(2)),
            Inst::Store(0, R(5), K(0)),
            Inst::Jump(0),
        ];
        let b = analyze(&plan(&ins, 12));
        assert!(!b.needs_check(1));
        assert!(b.needs_check(4));
        assert_eq!(b.guards[0].upper, End::parameter(2));
        assert_eq!(b.nonnegative, 4);
        ins[0] = Inst::Alu(4, JsArith::Shl, R(3), R(2));
        assert!(analyze(&plan(&ins, 12)).needs_check(1));
    }
}
