use super::*;

#[path = "address.rs"]
mod address;
#[path = "diamond.rs"]
mod diamond;

// Named scalar homes hold signed i32 Numbers. Temporaries can carry exact, unboxed
// 47-bit JS integers across instructions (e.g. scaled view indices). Two impossible
// Number encodings preserve original and explicitly cleared slots at arbitrary exits.
const ORIGINAL: u64 = i64::MIN as u64;
const CLEARED: u64 = ORIGINAL + 1;
const JS_UNDEF: u64 = ORIGINAL + 2;

const BORROWED: [(Gpr, Gpr); 4] = [
    (SHARED, HPC),
    (KBASE, TABLE),
    (INS, reg(26)),
    (reg(27), reg(28)),
];

pub(super) struct Homes(Vec<Option<Gpr>>);
impl Homes {
    fn new(p: &Plan, bounds: &bounds::Bounds) -> Self {
        let mut weight = vec![0_u32; p.slots * 2];
        let mut depth = vec![0_i32; p.ops.len() + 1];
        for (i, at) in p.ops.iter().enumerate() {
            if let Inst::Branch(_, _, _, t) | Inst::Jump(t) = at.ins
                && t <= at.pc
                && let Ok(start) = p.ops.binary_search_by_key(&t, |a| a.pc)
            {
                depth[start] += 1;
                depth[i + 1] -= 1;
            }
        }
        let mut level = 0;
        for (i, at) in p.ops.iter().enumerate() {
            level += depth[i];
            let frequency = 1 << level.clamp(0, 3);
            let (reads, writes) = at.ins.uses();
            for slot in bits(reads | writes) {
                weight[slot] += frequency;
            }
            for slot in bits(at.ins.array()) {
                if !matches!(at.ins, Inst::Length { .. }) {
                    weight[slot] += frequency;
                }
                if bounds.needs_check(i) || matches!(at.ins, Inst::Length { .. }) {
                    weight[slot + p.slots] += frequency;
                }
            }
        }
        let mut order: Vec<_> = (0..weight.len()).filter(|&i| weight[i] != 0).collect();
        order.sort_unstable_by_key(|&i| (core::cmp::Reverse(weight[i]), i));
        let regs = (4..=15)
            .map(reg)
            .chain(BORROWED.into_iter().flat_map(|(lo, hi)| [lo, hi]));
        let mut homes = vec![None; weight.len()];
        for (slot, reg) in order.into_iter().zip(regs) {
            homes[slot] = Some(reg);
        }
        Self(homes)
    }
    pub(super) fn load(&self, a: &mut Asm, slot: usize, scratch: Gpr) -> Gpr {
        if let Some(reg) = self.0[slot] {
            reg
        } else {
            a.ldr(scratch, Gpr::SP, (slot * 8) as i64);
            scratch
        }
    }
    fn arg(&self, a: &mut Asm, value: Arg, scratch: Gpr) -> Gpr {
        match value {
            Arg::R(slot) => self.load(a, slot, scratch),
            Arg::K(k) => {
                a.imm(scratch, i64::from(k) as u64);
                scratch
            }
        }
    }

    fn store(&self, a: &mut Asm, slot: usize, value: Gpr) {
        if let Some(r) = self.0[slot] {
            if r != value {
                a.mov(r, value);
            }
        } else {
            a.str(value, Gpr::SP, (slot * 8) as i64);
        }
    }
}
/// Significant signed bits; an exact product of a-bit and b-bit operands fits in
/// a+b signed bits. A power-of-two factor only adds its shift count.
fn width(arg: Arg, widths: &[u8]) -> u8 {
    match arg {
        Arg::R(s) => widths[s],
        Arg::K(k) => (33 - (if k < 0 { !k } else { k }).leading_zeros()) as u8,
    }
}

fn guard_width(a: &mut Asm, value: Gpr, width: u8, exit: Label) {
    a.put(a::bitfield_alias(
        BitfieldAlias::Sbfx,
        X,
        X3,
        value,
        0,
        u32::from(width),
    ));
    a.put(a::cmp(X, value, X3, Shift::Lsl, 0));
    a.b_cond(Cond::Ne, exit);
}

fn arithmetic(
    a: &mut Asm,
    h: &Homes,
    widths: &mut [u8],
    locals: usize,
    d: usize,
    op: JsArith,
    mut left: Arg,
    mut right: Arg,
    exit: Label,
) {
    if matches!(left, Arg::K(_))
        && matches!(
            op,
            JsArith::Add | JsArith::Mul | JsArith::And | JsArith::Or | JsArith::Xor
        )
    {
        core::mem::swap(&mut left, &mut right);
    }
    let (lb, rb) = (width(left, widths), width(right, widths));
    let limit = if d < locals { 32 } else { 47 };
    let l = h.arg(a, left, X0);
    // Checked operations compute in scratch so a miss has not written either operand.
    let mut out = X2;
    let mut bits = match op {
        JsArith::Add | JsArith::Sub => {
            let need = lb.max(rb) + 1;
            let word_check = need > limit && limit == 32 && lb <= 32 && rb <= 32;
            let (w, f) = match (op, word_check) {
                (JsArith::Add, true) => (W, AddSub::Adds),
                (JsArith::Sub, true) => (W, AddSub::Subs),
                (JsArith::Add, false) => (X, AddSub::Add),
                _ => (X, AddSub::Sub),
            };
            if need <= limit {
                out = h.0[d].unwrap_or(X2);
            }
            if let Arg::K(k @ 0..=4095) = right {
                a.put(a::add_imm(f, w, out, l, k as u32, false));
            } else {
                let r = h.arg(a, right, X1);
                a.put(a::add_shifted(f, w, out, l, r, Shift::Lsl, 0));
            }
            if word_check {
                a.b_cond(Cond::Vs, exit);
                a.put(a::extend(a::ExtendOp::Sxtw, X, out, out));
                32
            } else {
                need
            }
        }
        JsArith::Mul => {
            let positive = matches!(right, Arg::K(k) if k > 0);
            let shift = match right {
                Arg::K(k) if k > 0 && (k as u32).is_power_of_two() => Some(k.trailing_zeros()),
                _ => None,
            };
            let need = shift.map_or(lb + rb, |n| lb + n as u8);
            if positive && need <= limit {
                out = h.0[d].unwrap_or(X2);
            }
            if let Some(n) = shift {
                if need >= 64 {
                    guard_width(a, l, 63 - n as u8, exit);
                }
                a.put(a::shift_imm(Shift::Lsl, X, out, l, n));
            } else if matches!(right, Arg::K(3)) {
                a.put(a::add_shifted(AddSub::Add, X, out, l, l, Shift::Lsl, 1));
            } else {
                let r = h.arg(a, right, X1);
                if need >= 64 {
                    // Prove a full mathematical product fits i64 before relying on its
                    // machine result. Other products leave to JS, including imprecise ones.
                    if lb > 32 {
                        guard_width(a, l, 32, exit);
                    }
                    if rb > 32 {
                        guard_width(a, r, 32, exit);
                    }
                }
                a.put(a::mul(X, out, l, r));
                if !positive {
                    let nonzero = a.label();
                    a.cbz(true, X, out, nonzero);
                    a.put(a::logical_reg(Logic::Orr, X, X3, l, r, Shift::Lsl, 0));
                    a.put(a::cmp_imm(X, X3, 0, false));
                    a.b_cond(Cond::Lt, exit);
                    a.bind(nonzero);
                }
            }
            need
        }
        JsArith::And | JsArith::Or | JsArith::Xor => {
            let f = match op {
                JsArith::And => Logic::And,
                JsArith::Or => Logic::Orr,
                _ => Logic::Eor,
            };
            out = h.0[d].unwrap_or(X2);
            let narrow = lb <= 32 && rb <= 32;
            let mask = matches!((op, right), (JsArith::And, Arg::K(0..)));
            let w = if narrow || mask { X } else { W };
            if let Arg::K(k) = right
                && let Ok(word) = a::logical_imm(f, w, out, l, i64::from(k) as u64)
            {
                a.put(Ok(word));
            } else {
                let r = h.arg(a, right, X1);
                a.put(a::logical_reg(f, w, out, l, r, Shift::Lsl, 0));
            }
            if !narrow && !mask {
                a.put(a::extend(a::ExtendOp::Sxtw, X, out, out));
            }
            if mask { rb } else { 32 }
        }
        JsArith::Shl | JsArith::Shr | JsArith::Ushr => {
            let shift = match op {
                JsArith::Shl => Shift::Lsl,
                JsArith::Shr => Shift::Asr,
                _ => Shift::Lsr,
            };
            let wide = op == JsArith::Shr && lb <= 32 && matches!(right, Arg::K(_));
            let need = if op == JsArith::Ushr && !matches!(right, Arg::K(n) if n & 31 != 0) {
                33
            } else {
                32
            };
            if need <= limit {
                out = h.0[d].unwrap_or(X2);
            }
            if let Arg::K(k) = right {
                a.put(a::shift_imm(
                    shift,
                    if wide { X } else { W },
                    out,
                    l,
                    (k as u32) & 31,
                ));
            } else {
                let r = h.arg(a, right, X1);
                let f = match shift {
                    Shift::Lsl => a::DataReg::Lsl,
                    Shift::Asr => a::DataReg::Asr,
                    _ => a::DataReg::Lsr,
                };
                a.put(a::data_reg(f, W, out, l, r));
            }
            if !wide && op != JsArith::Ushr {
                a.put(a::extend(a::ExtendOp::Sxtw, X, out, out));
            }
            need
        }
        _ => unreachable!("recognized integer operation"),
    };
    if bits > limit {
        guard_width(a, out, limit, exit);
        bits = limit;
    }
    h.store(a, d, out);
    widths[d] = bits;
}

/// One stub per distinct guest continuation and deferred frame recipe. During a guard
/// the instruction has not assigned its result; a successful external edge uses the
/// following frame state instead. Statistics split otherwise-identical stubs only when
/// explicitly requested.
#[derive(Default)]
struct Exits {
    labels: fast_hash::FastMap<(usize, Option<u32>, optimizer::Recipe), Label>,
    counted: bool,
}

impl Exits {
    fn at(
        &mut self,
        a: &mut Asm,
        pc: usize,
        event: Option<Event>,
        recipe: optimizer::Recipe,
    ) -> Label {
        let event = event.filter(|_| self.counted).map(|e| e as u32);
        *self
            .labels
            .entry((pc, event, recipe))
            .or_insert_with(|| a.label())
    }
}

fn save_pairs(a: &mut Asm, offset: i64, op: PairOp) {
    a.add_const(X0, Gpr::SP, offset);
    for (i, (lo, hi)) in BORROWED.into_iter().enumerate() {
        a.put(a::ldst_pair(
            op,
            lo,
            hi,
            PairAddr::Offset(X0, 16 * i as i64),
        ));
    }
}

/// No helper, allocation or safepoint runs between binding and materialization.
fn materialize(a: &mut Asm, h: &Homes, p: &Plan) {
    a.imm(X16, INT_HI);
    a.imm(X17, UNBOUND);
    a.imm(X2, ORIGINAL);
    a.imm(X3, CLEARED);
    let clearable = p.ops.iter().fold(0, |m, at| match at.ins {
        Inst::Clear(c) => m | c,
        _ => m,
    });
    let undef = p.ops.iter().fold(0u64, |m, at| match at.ins {
        Inst::Undefined(d) => m | (1 << d),
        _ => m,
    });
    for slot in bits(p.writes) {
        let r = h.load(a, slot, X0);
        let skip = a.label();
        if p.inputs & (1 << slot) == 0 {
            a.put(a::cmp(X, r, X2, Shift::Lsl, 0));
            a.b_cond(Cond::Eq, skip);
        }
        a.mov(X1, r);
        a.box_int(X1, X16);
        if clearable & (1 << slot) != 0 {
            a.put(a::cmp(X, r, X3, Shift::Lsl, 0));
            a.put(a::cond_select(CondSel::Csel, X, X1, X17, X1, Cond::Eq));
        }
        if undef & (1 << slot) != 0 {
            a.imm(X0, JS_UNDEF);
            // A spilled home had been read into X0; reload it now using scratch X2 and
            // restore ORIGINAL afterwards for subsequent slots' sentinel tests.
            let raw = h.load(a, slot, X2);
            a.put(a::cmp(X, raw, X0, Shift::Lsl, 0));
            a.imm(X0, UNDEFINED);
            a.put(a::cond_select(CondSel::Csel, X, X1, X0, X1, Cond::Eq));
            a.imm(X2, ORIGINAL);
        }
        a.str(X1, BASE, (8 * slot) as i64);
        a.bind(skip);
    }
}

fn materialize_methods(a: &mut Asm, p: &Plan) {
    for at in &p.ops {
        let Inst::Imul(m) = at.ins else { continue };
        if !m.deferred_window {
            continue;
        }
        let offset = method_offset(p, m);
        let skip = a.label();
        a.ldr(X0, Gpr::SP, offset + 24);
        a.imm(X2, ORIGINAL);
        a.put(a::cmp(X, X0, X2, Shift::Lsl, 0));
        a.b_cond(Cond::Eq, skip);
        stage_method(a, m, offset);
        stage_arg(a, m.args[0], X0, m.window + 1);
        if matches!(m.args[1], method::Input32::Slot(_)) {
            a.ldr(X1, Gpr::SP, offset + 32);
        }
        stage_arg(a, m.args[1], X1, m.window + 2);
        a.bind(skip);
    }
}

fn fix_clears(a: &mut Asm, h: &Homes, recipe: optimizer::Recipe) {
    if recipe.clear | recipe.clear_changed == 0 {
        return;
    }
    a.imm(X0, CLEARED);
    for s in bits(recipe.clear) {
        h.store(a, s, X0);
    }
    if recipe.clear_changed != 0 {
        a.imm(X2, ORIGINAL);
        for s in bits(recipe.clear_changed) {
            let skip = a.label();
            let r = h.load(a, s, X1);
            a.put(a::cmp(X, r, X2, Shift::Lsl, 0));
            a.b_cond(Cond::Eq, skip);
            h.store(a, s, X0);
            a.bind(skip);
        }
    }
}

fn load_bindings(a: &mut Asm, p: &Plan, homes: &Homes) {
    for word in bits(p.inputs | p.arrays).chain(bits(p.arrays).map(|s| s + p.slots)) {
        if let Some(r) = homes.0[word] {
            a.ldr(r, Gpr::SP, (word * 8) as i64);
        }
    }
    if p.writes & !p.inputs != 0 {
        a.imm(X0, ORIGINAL);
        for s in bits(p.writes & !p.inputs) {
            homes.store(a, s, X0);
        }
    }
}

fn method_offset(p: &Plan, site: method::Imul) -> i64 {
    (16 * p.slots + 40 * site.binding) as i64
}

fn stage_method(a: &mut Asm, site: method::Imul, offset: i64) {
    for (word, dst) in [(0, site.global), (1, site.window - 2), (2, site.window)] {
        if word == 0 && (dst == site.window || dst == site.window - 2) {
            continue;
        }
        a.ldr(X3, Gpr::SP, offset + word * 8);
        a.str(X3, BASE, (8 * dst) as i64);
    }
}

fn stage_arg(a: &mut Asm, arg: method::Input32, raw: Gpr, slot: usize) {
    match arg {
        method::Input32::Slot(_) => {
            a.mov(X3, raw);
            a.box_native_int(X3);
        }
        method::Input32::Constant(v) => a.imm(X3, v.to_bits()),
    }
    a.str(X3, BASE, (8 * slot) as i64);
}

fn imul(a: &mut Asm, p: &Plan, h: &Homes, site: method::Imul) {
    let offset = method_offset(p, site);
    let mut raw = |v, tmp| match v {
        method::Input32::Slot(s) => h.load(a, s, tmp),
        method::Input32::Constant(v) => {
            a.imm_one(tmp, i64::from(v.as_int() as i32) as u64);
            tmp
        }
    };
    let l = raw(site.args[0], X0);
    let r = raw(site.args[1], X1);
    if site.deferred_window {
        // Distinct from ORIGINAL even for ToInt32(-2^31). Keep the complete Number,
        // not its truncated product operand, for a later observer of the window.
        a.str(l, Gpr::SP, offset + 24);
        if matches!(site.args[1], method::Input32::Slot(_)) {
            a.str(r, Gpr::SP, offset + 32);
        }
    } else {
        stage_method(a, site, offset);
        stage_arg(a, site.args[0], l, site.window + 1);
        stage_arg(a, site.args[1], r, site.window + 2);
    }
    let d = h.0[site.dst].unwrap_or(X2);
    a.put(a::mul(W, d, l, r));
    a.put(a::extend(a::ExtendOp::Sxtw, X, d, d));
    h.store(a, site.dst, d);
}

fn emit_body(
    a: &mut Asm,
    p: &Plan,
    homes: &Homes,
    cold: &optimizer::ColdSlots,
    bounds: &bounds::Bounds,
    targets: &[u8],
    checked: bool,
    exits: &mut Exits,
) {
    let spans =
        address::Spans::new(p, targets, |i| checked || bounds.needs_check(i)).prepare(a, homes, p);
    let labels: Vec<_> = p.ops.iter().map(|_| a.label()).collect();
    let index = |pc| p.ops.binary_search_by_key(&pc, |at| at.pc).ok();
    let mut omit_until = 0;
    let mut selected_join = None;
    // Named slots always fit i32. A straight-line block may know more; at a join
    // only a temporary's 47-bit representation invariant survives.
    let mut widths = vec![47; p.slots];
    widths[..p.locals].fill(32);
    for (i, at) in p.ops.iter().enumerate() {
        a.bind(labels[i]);
        if i < omit_until {
            continue;
        }
        let before = cold.before(i);
        let after = cold.after(i);
        let fail = exits.at(a, at.pc, Some(Event::Guard), before);
        if targets[i] != 0 && selected_join != Some(i) {
            widths[..p.locals].fill(32);
            widths[p.locals..].fill(47);
        }
        if diamond::try_emit(a, homes, &p.ops, targets, i, &mut widths, p.locals, fail) {
            omit_until = i + 4;
            selected_join = (targets[omit_until] == 1).then_some(omit_until);
            continue;
        }
        let target = |a: &mut Asm, t, exits: &mut Exits| {
            index(t).map_or_else(|| exits.at(a, t, None, after), |j| labels[j])
        };
        let jump = |a: &mut Asm, t, exits: &mut Exits| {
            if t <= at.pc {
                let poll = exits.at(a, at.pc, Some(Event::Poll), before);
                a.mem(IntMem::LdrW, X3, TH, TH_POLL);
                a.cbz(true, W, X3, poll);
            }
            let dest = target(a, t, exits);
            a.b(Target::Label(dest));
        };
        spans.emit_guard(a, homes, p, i, fail);
        match at.ins {
            Inst::Exit => {
                // An unsupported instruction is a planned continuation, not a failed guard.
                let ordinary = exits.at(a, at.pc, None, before);
                a.b(Target::Label(ordinary));
                continue;
            }
            Inst::Undefined(d) => {
                a.imm(X0, JS_UNDEF);
                homes.store(a, d, X0);
            }
            Inst::Length { dst, array, .. } => {
                let n = homes.load(a, p.slots + array, X0);
                homes.store(a, dst, n);
                widths[dst] = 32;
            }
            Inst::Imul(m) => {
                imul(a, p, homes, m);
                widths[m.dst] = 32;
            }
            Inst::Clear(_) => {
                let mask = cold.clear(i);
                if mask != 0 {
                    a.imm(X0, CLEARED);
                    for s in bits(mask) {
                        homes.store(a, s, X0);
                    }
                }
            }
            Inst::Copy(dst, src) => {
                let r = homes.arg(a, src, X0);
                let bits = width(src, &widths);
                if dst < p.locals && bits > 32 {
                    guard_width(a, r, 32, fail);
                }
                widths[dst] = if dst < p.locals { bits.min(32) } else { bits };
                homes.store(a, dst, r);
            }
            Inst::Alu(d, f, l, r) => arithmetic(a, homes, &mut widths, p.locals, d, f, l, r, fail),
            Inst::Load(_, s, k) | Inst::Store(s, k, _) => {
                let k = homes.arg(a, k, X0);
                if (checked || bounds.needs_check(i)) && !spans.covered(i) {
                    let len = homes.load(a, p.slots + s, X1);
                    a.put(a::cmp(X, k, len, Shift::Lsl, 0));
                    a.b_cond(Cond::Hs, fail);
                }
                let ptr = homes.load(a, s, X1);
                let addr = Addr::Index(ptr, k, IndexExt::Lsl, true);
                if let Inst::Load(d, ..) = at.ins {
                    let reg = homes.0[d].unwrap_or(X2);
                    a.put(a::ldst(IntMem::Ldrsw, reg, addr));
                    homes.store(a, d, reg);
                    widths[d] = 32;
                } else if let Inst::Store(_, _, v) = at.ins {
                    let r = homes.arg(a, v, X2);
                    a.put(a::ldst(IntMem::StrW, r, addr));
                }
            }
            Inst::Jump(t) => {
                jump(a, t, exits);
                continue;
            }
            Inst::Branch(left, right, cond, t) => {
                let l = homes.arg(a, left, X0);
                if let Arg::K(k @ 0..=4095) = right {
                    a.put(a::cmp_imm(X, l, k as u32, false));
                } else {
                    let r = homes.arg(a, right, X1);
                    a.put(a::cmp(X, l, r, Shift::Lsl, 0));
                }
                if t > at.pc {
                    let taken = target(a, t, exits);
                    a.b_cond(cond, taken);
                } else {
                    let skip = a.label();
                    a.b_cond(cond.invert(), skip);
                    jump(a, t, exits);
                    a.bind(skip);
                }
            }
        }
        if p.ops.get(i + 1).is_none_or(|next| next.pc != at.next) {
            jump(a, at.next, exits);
        }
    }
}

pub(in super::super) fn emit(c: &mut Compiler<'_, '_>, p: &Plan, state: &super::super::super::RegionState) {
    let first = p.header();
    let bounds = bounds::analyze(p);
    let homes = Homes::new(p, &bounds);
    let cold = optimizer::ColdSlots::new(p);
    let methods = p
        .ops
        .iter()
        .filter(|at| matches!(at.ins, Inst::Imul(_)))
        .count();
    let save = (p.slots * 16 + methods * 40).next_multiple_of(16) as i64;
    let frame = save + 80; // 4 borrowed register pairs, original LR, alignment.
    let a = &mut c.asm;
    let (entry, ordinary, rejected, restore) = (a.label(), a.label(), a.label(), a.label());
    // A retired region (`RegionState::note_reject`) runs its header as an ordinary loop.
    a.imm(X16, state.retired_flag() as u64);
    a.mem(IntMem::Ldrb, X16, X16, 0);
    a.cbz(false, W, X16, entry);
    a.bind(ordinary);
    let section = core::mem::replace(&mut a.section, Section::Cold);
    a.bind(entry);
    a.add_const(Gpr::SP, Gpr::SP, -frame);
    a.str(Gpr::LR, Gpr::SP, frame - 16);
    // Resolve properties before borrowing any backing address. No user code or
    // getter runs on a miss; ordinary bytecode performs the complete lookup.
    let (bad_length, bad_method) = (a.label(), a.label());
    let mut lengths = 0_u64;
    for at in &p.ops {
        match at.ins {
            Inst::Length { array, site, .. } if lengths & (1 << array) == 0 => {
                lengths |= 1 << array;
                a.mov(X0, TH);
                a.mov(X1, BASE);
                a.mov(X2, KBASE);
                a.imm(X3, array as u64);
                a.imm(X4, site as u64);
                a.imm(X16, method::bind_length as *const () as usize as u64);
                a.put(a::branch_reg(BranchReg::Blr, X16));
                a.cbz(false, W, X0, bad_length);
            }
            Inst::Imul(m) => {
                a.mov(X0, TH);
                a.mov(X1, BASE);
                a.mov(X2, KBASE);
                a.imm(X3, m.global_site as u64);
                a.imm(X4, m.attr_site as u64);
                a.add_const(X5, Gpr::SP, method_offset(p, m));
                a.imm(X16, math::bind as *const () as usize as u64);
                a.put(a::branch_reg(BranchReg::Blr, X16));
                a.cbz(false, W, X0, bad_method);
            }
            _ => {}
        }
    }
    a.mov(X0, TH);
    a.mov(X1, BASE);
    a.mov(X2, KBASE);
    a.imm(X3, p.inputs);
    a.imm(X4, p.arrays);
    a.add_const(X5, Gpr::SP, 0);
    // An IEEE Number may be unboxed for a comparison, integer-indexed access, or
    // ToInt32 op. MOVE and ordinary arithmetic must preserve/propagate the boxed
    // representation seen by the debugger and Python interop on a precise exit.
    let float_inputs = p
        .ops
        .iter()
        .fold(p.inputs & !p.writes, |mask, at| match at.ins {
            Inst::Copy(_, v) => mask & !v.reads(),
            Inst::Imul(m) => mask & !m.reads(),
            Inst::Alu(_, JsArith::Add | JsArith::Sub | JsArith::Mul, l, r) => {
                mask & !(l.reads() | r.reads())
            }
            _ => mask,
        });
    a.imm(X6, float_inputs);
    a.imm(X7, core::ptr::from_ref(state).addr() as u64);
    a.imm(X16, bind as *const () as usize as u64);
    a.put(a::branch_reg(BranchReg::Blr, X16));
    a.cbz(false, W, X0, rejected);
    save_pairs(a, save, PairOp::StpX);
    load_bindings(a, p, &homes);
    for at in &p.ops {
        if let Inst::Imul(m) = at.ins
            && m.deferred_window
        {
            a.imm(X0, ORIGINAL);
            a.str(X0, Gpr::SP, method_offset(p, m) + 24);
        }
    }
    let checked = (0..p.ops.len())
        .any(|i| !bounds.needs_check(i))
        .then(|| a.label());
    if let Some(checked) = checked {
        bounds.emit_guards(a, &homes, checked, p.slots);
    }
    let mut exits = Exits {
        counted: c.input.step_counts.is_some(),
        ..Default::default()
    };
    let targets = diamond::targets(&p.ops);
    let first_fixup = a.fixups.len();
    let first_label = a.labels.len();
    emit_body(a, p, &homes, &cold, &bounds, &targets, false, &mut exits);
    if let Some(checked) = checked {
        // An extent is an optimization, not an eligibility requirement. A tight or
        // negative limit takes a native version which guards each original access.
        a.bind(checked);
        if exits.counted {
            save_pairs(a, save, PairOp::LdpX);
            a.mov(X0, KBASE);
            a.imm(X1, first as u64);
            a.imm(X2, Event::Extent as u64);
            a.imm(X16, note as *const () as usize as u64);
            a.put(a::branch_reg(BranchReg::Blr, X16));
            load_bindings(a, p, &homes);
        }
        emit_body(a, p, &homes, &cold, &bounds, &targets, true, &mut exits);
    }

    // Unchecked arithmetic and proven-safe paths need no deoptimization stubs.
    let mut referenced = vec![false; a.labels.len() - first_label];
    for (_, _, t) in a.fixups_from(first_fixup) {
        if let Fixup::Label(Label(i)) = t
            && i >= first_label
        {
            referenced[i - first_label] = true;
        }
    }
    a.bind(restore);
    materialize(a, &homes, p);
    materialize_methods(a, p);
    save_pairs(a, save, PairOp::LdpX);
    a.mov(X1, Gpr::LR);
    a.ldr(Gpr::LR, Gpr::SP, frame - 16);
    a.add_const(Gpr::SP, Gpr::SP, frame);
    a.put(a::branch_reg(BranchReg::Ret, X1));
    // In key order.
    let mut stubs: Vec<_> = exits.labels.into_iter().collect();
    stubs.sort_unstable_by_key(|&(key, _)| key);
    for ((pc, event, recipe), label) in stubs {
        a.bind(label);
        if !referenced[label.0 - first_label] {
            continue;
        }
        fix_clears(a, &homes, recipe);
        a.branch(a::bl(0), Target::Label(restore));
        if let Some(event) = event {
            // No numeric home survives restore. Only diagnostic code counts the exit.
            a.put(a::ldst_pair(
                PairOp::StpX,
                Gpr::LR,
                Gpr::ZR,
                PairAddr::Pre(Gpr::SP, -16),
            ));
            a.mov(X0, KBASE);
            a.imm(X1, pc as u64);
            a.imm(X2, u64::from(event));
            a.imm(X16, note as *const () as usize as u64);
            a.put(a::branch_reg(BranchReg::Blr, X16));
            a.put(a::ldst_pair(
                PairOp::LdpX,
                Gpr::LR,
                Gpr::ZR,
                PairAddr::Post(Gpr::SP, 16),
            ));
        }
        a.b(Target::Label(if pc == first {
            ordinary
        } else {
            c.pcs[pc]
        }));
    }
    for (label, used, event) in [
        (bad_length, lengths != 0, Event::Length),
        (bad_method, methods != 0, Event::Method),
    ] {
        a.bind(label);
        if used {
            if c.input.step_counts.is_some() {
                a.mov(X0, KBASE);
                a.imm(X1, first as u64);
                a.imm(X2, event as u64);
                a.imm(X16, note as *const () as usize as u64);
                a.put(a::branch_reg(BranchReg::Blr, X16));
            }
            a.imm(X0, core::ptr::from_ref(state).addr() as u64);
            a.imm(X16, super::rejected as *const () as usize as u64);
            a.put(a::branch_reg(BranchReg::Blr, X16));
            a.b(Target::Label(rejected));
        }
    }
    a.bind(rejected);
    a.ldr(Gpr::LR, Gpr::SP, frame - 16);
    a.add_const(Gpr::SP, Gpr::SP, frame);
    a.b(Target::Label(ordinary));
    a.section = section;
}
