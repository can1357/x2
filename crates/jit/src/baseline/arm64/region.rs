//! A closed path through a JS loop, not a trace of one observed branch outcome. Sources
//! are signed i32 Numbers and exact, fixed, private Int32Array views. Other bytecodes and
//! failed guards leave at the original instruction. The frame stays rooted; no callback
//! runs with a borrowed span. A taken back edge with pending work materializes into the
//! ordinary latch, which services the poll and can re-enter with fresh bindings.
use super::*;
use compiler::opflags as f;
use vm::js_runtime::buffers;

mod bounds;
mod emit;
mod math;
mod method;
mod optimizer;
pub(super) use emit::emit;

#[derive(Clone, Copy)]
enum Arg {
    R(usize),
    K(i32),
}
impl Arg {
    fn reads(self) -> u64 {
        match self {
            Self::R(slot) => 1 << slot,
            Self::K(_) => 0,
        }
    }
}
#[derive(Clone, Copy)]
enum Inst {
    Copy(usize, Arg),
    Alu(usize, JsArith, Arg, Arg),
    Load(usize, usize, Arg),
    Length {
        dst: usize,
        array: usize,
        site: usize,
    },
    Undefined(usize),
    Imul(method::Imul),
    Store(usize, Arg, Arg),
    Branch(Arg, Arg, Cond, usize),
    Jump(usize),
    Clear(u64),
    Exit,
}
impl Inst {
    fn uses(self) -> (u64, u64) {
        match self {
            Self::Copy(d, a) | Self::Load(d, _, a) => (a.reads(), 1 << d),
            Self::Alu(d, _, a, b) => (a.reads() | b.reads(), 1 << d),
            Self::Branch(a, b, ..) | Self::Store(_, a, b) => (a.reads() | b.reads(), 0),
            Self::Length { dst, .. } | Self::Undefined(dst) => (0, 1 << dst),
            Self::Imul(m) => (m.reads(), 1 << m.dst),
            Self::Clear(mask) => (0, mask),
            Self::Exit | Self::Jump(_) => (0, 0),
        }
    }

    fn array(self) -> u64 {
        match self {
            Self::Load(_, r, _) | Self::Store(r, ..) | Self::Length { array: r, .. } => 1 << r,
            _ => 0,
        }
    }

    fn successors(self, next: usize) -> [Option<usize>; 2] {
        match self {
            Self::Exit => [None, None],
            Self::Jump(t) => [Some(t), None],
            Self::Branch(_, _, _, t) => [Some(t), Some(next)],
            _ => [Some(next), None],
        }
    }
}
struct At {
    pc: usize,
    next: usize,
    ins: Inst,
}
pub(super) struct Plan {
    ops: Vec<At>,
    arrays: u64,
    inputs: u64,
    writes: u64,
    slots: usize,
    locals: usize,
}
impl Plan {
    pub(super) fn header(&self) -> usize {
        self.ops[0].pc
    }

    /// Whether the planned loop contains an internal conditional branch whose arms both
    /// stay inside the region (a multi-block numeric CFG rather than a straight path with
    /// guard exits).
    pub(super) fn is_branchy(&self) -> bool {
        let Some(first) = self.ops.first().map(|at| at.pc) else {
            return false;
        };
        let last = self.ops.last().map_or(first, |at| at.pc);
        let in_region = |target: usize| {
            (first..=last).contains(&target)
                && self
                    .ops
                    .binary_search_by_key(&target, |at| at.pc)
                    .is_ok_and(|i| !matches!(self.ops[i].ins, Inst::Exit))
        };
        self.ops.iter().any(|at| {
            matches!(at.ins, Inst::Branch(..))
                && at.pc != last
                && at.ins.successors(at.next).into_iter().flatten().all(in_region)
        })
    }
}
fn bits(mut set: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if set == 0 {
            return None;
        }
        let i = set.trailing_zeros();
        set &= set - 1;
        Some(i as usize)
    })
}
/// The registers a region can name: its slot sets (`Plan::inputs`, `writes`, `Inst::Clear`)
/// are `u64` masks, so code that touches a higher register is not compiled as a region.
const MASK_SLOTS: usize = u64::BITS as usize;

fn decode(input: &Input<'_>, pc: usize, next: usize) -> Option<Inst> {
    let ins = input.canon[pc];
    let slots = input.code.framesize().min(MASK_SLOTS);
    let slot = |n| (n < slots).then_some(n);
    let arg = |v| match v {
        Operand::R(n) => slot(n).map(Arg::R),
        Operand::K(n) => {
            let v = *input.code.consts().get(n)?;
            if !v.is_int() {
                return None;
            }
            i32::try_from(v.as_int()).ok().map(Arg::K)
        }
    };
    let target = |delta| {
        next.checked_add_signed(delta)
            .filter(|&t| t < input.canon.len())
    };
    let (a, b, c) = (ins.a(), ins.b(), ins.c());
    Some(match ins.op()? {
        Op::LOAD_SMALLINT => Inst::Copy(slot(a)?, Arg::K(i32::try_from(ins.sd()).ok()?)),
        Op::MOVE => Inst::Copy(slot(a)?, Arg::R(slot(ins.d())?)),
        Op::LOAD_CONST if *input.code.consts().get(ins.d())? == Value::UNDEFINED => {
            Inst::Undefined(slot(a)?)
        }
        Op::LOAD_CONST => Inst::Copy(slot(a)?, arg(Operand::K(ins.d()))?),
        Op::CLEAR => {
            let end = a.checked_add(ins.d())?;
            if end > slots {
                return None;
            }
            Inst::Clear((a..end).fold(0, |mask, r| mask | (1u64 << r)))
        }
        Op::JS_GET_PROP if method::name_is(input.code.attr_sites().get(c)?.name, b"length") => {
            Inst::Length {
                dst: slot(a)?,
                array: slot(b)?,
                site: c,
            }
        }
        Op::JS_GET_ELEM => Inst::Load(slot(a)?, slot(b)?, Arg::R(slot(c)?)),
        Op::JS_SET_ELEM => Inst::Store(slot(b)?, Arg::R(slot(c)?), Arg::R(slot(a)?)),
        Op::JS_BR_CMP => {
            let ((a, b), cmp, _, on) = JsCmp::branch(ins)?;
            let cond = js_cond(cmp);
            Inst::Branch(
                arg(a)?,
                arg(b)?,
                if on { cond } else { cond.invert() },
                target(input.canon[pc + 1].x_displacement())?,
            )
        }
        Op::JS_BR_TRUTHY => {
            let cond = if b == f::JS_BR_IF_TRUE as usize {
                Cond::Ne
            } else {
                Cond::Eq
            };
            Inst::Branch(
                Arg::R(slot(a)?),
                Arg::K(0),
                cond,
                target(input.canon[pc + 1].x_displacement())?,
            )
        }
        Op::JMP => Inst::Jump(target(ins.sd())?),
        Op::JS_BINOP | Op::JS_BINOP_K => {
            let (op, (left, right)) = JsArith::of(ins, input.canon[pc + 1].bits())?;
            if matches!(op, JsArith::Div | JsArith::Mod | JsArith::Cmp(..)) {
                return None;
            }
            Inst::Alu(slot(a)?, op, arg(left)?, arg(right)?)
        }
        Op::JS_UNARY => {
            let (d, v) = (slot(a)?, Arg::R(slot(b)?));
            match c as u32 {
                f::JS_UNARY_POS | f::JS_UNARY_TONUMERIC => Inst::Copy(d, v),
                f::JS_UNARY_INC => Inst::Alu(d, JsArith::Add, v, Arg::K(1)),
                f::JS_UNARY_DEC => Inst::Alu(d, JsArith::Sub, v, Arg::K(1)),
                f::JS_UNARY_NEG => Inst::Alu(d, JsArith::Mul, v, Arg::K(-1)),
                f::JS_UNARY_BITNOT => Inst::Alu(d, JsArith::Xor, v, Arg::K(-1)),
                _ => return None,
            }
        }
        Op::NOP => Inst::Clear(0),
        _ => return None,
    })
}
/// The decoded instructions of a code's loops, by word, shared by the plans of nested loops
/// (each instruction decoded once).
struct Decoded {
    /// The first word cached.
    base: usize,
    /// Per word from `base`: the end of the instruction starting there (`None`: unknown).
    next: Vec<Option<Option<usize>>>,
    /// Per word from `base`: the decoding of the instruction starting there.
    ins: Vec<Option<Inst>>,
}

impl Decoded {
    /// The end of the instruction at `pc`: `None` when its length is unknown.
    fn next(&mut self, input: &Input<'_>, pc: usize) -> Option<usize> {
        let at = pc - self.base;
        if let Some(known) = self.next[at] {
            return known;
        }
        let next = if let Some((next, call)) = method::recognize(input, pc) {
            self.ins[at] = Some(Inst::Imul(call));
            Some(next)
        } else {
            instruction_len(input.canon, pc).map(|len| pc + len)
        };
        self.next[at] = Some(next);
        next
    }

    /// The decoding of the instruction at `pc`, which ends at `next` ([`Self::next`]).
    fn ins(&mut self, input: &Input<'_>, pc: usize, next: usize) -> Inst {
        *self.ins[pc - self.base]
            .get_or_insert_with(|| decode(input, pc, next).unwrap_or(Inst::Exit))
    }
}

fn plan(input: &Input<'_>, decoded: &mut Decoded, first: usize, last: usize) -> Option<Plan> {
    // Limit compile cost, not trip count. Sparse exceptional arms remain ordinary exits.
    if last - first > 512 {
        return None;
    }
    let mut ops = Vec::with_capacity(last + 1 - first);
    let mut pc = first;
    while pc <= last {
        let next = decoded.next(input, pc)?;
        // Decoded once reached (below): only reachable instructions are inspected.
        ops.push(At { pc, next, ins: Inst::Exit });
        pc = next;
    }

    // Per word of the loop: the index of the instruction starting there.
    let mut starts = vec![u32::MAX; last + 1 - first];
    for (i, at) in ops.iter().enumerate() {
        starts[at.pc - first] = i as u32;
    }
    let index = |pc: usize| {
        let i = *starts.get(pc.checked_sub(first)?)?;
        (i != u32::MAX).then_some(i as usize)
    };
    let mut reach = vec![false; ops.len()];
    let mut todo = vec![0];
    let mut back = false;
    let (mut arrays, mut reads, mut writes, mut stages) = (0, 0, 0, 0);
    while let Some(i) = todo.pop() {
        if core::mem::replace(&mut reach[i], true) {
            continue;
        }
        let at = &mut ops[i];
        at.ins = decoded.ins(input, at.pc, at.next);
        let at = &ops[i];
        let (r, w) = at.ins.uses();
        reads |= r;
        writes |= w;
        arrays |= at.ins.array();
        if let Inst::Imul(m) = at.ins {
            stages |= m.stages();
        }
        for t in at.ins.successors(at.next).into_iter().flatten() {
            back |= t == first && at.pc == last;
            if (first..=last).contains(&t) {
                todo.push(index(t)?);
            }
        }
    }
    if !back
        || arrays == 0
        || arrays & (reads | writes) != 0
        || stages & (arrays | reads | writes) != 0
    {
        return None;
    }

    // Backwards liveness over both arms and all backedges. Speculatively bind only
    // upward-exposed operands; a read of a CLEARed slot would not be an integer.
    // Per reachable instruction (last first): its index, successors' indices, reads, writes
    // and the slots whose liveness after it rejects the plan (a `CLEAR`, an `Undefined`).
    let flow: Vec<(usize, [usize; 2], u64, u64, u64)> = (0..ops.len())
        .rev()
        .filter(|&i| reach[i])
        .map(|i| {
            let at = &ops[i];
            let [a, b] = at.ins.successors(at.next).map(|t| t.and_then(index).unwrap_or(usize::MAX));
            let (r, w) = at.ins.uses();
            let rejects = match at.ins {
                Inst::Clear(mask) => mask,
                Inst::Undefined(d) => 1 << d,
                _ => 0,
            };
            (i, [a, b], r, w, rejects)
        })
        .collect();
    let mut live = vec![0; ops.len()];
    let live_at = |live: &[u64], j: usize| if j == usize::MAX { 0 } else { live[j] };
    loop {
        let mut changed = false;
        for &(i, [a, b], r, w, rejects) in &flow {
            let out = live_at(&live, a) | live_at(&live, b);
            if rejects & out != 0 {
                return None;
            }
            let before = r | (out & !w);
            changed |= before != live[i];
            live[i] = before;
        }
        if !changed {
            break;
        }
    }
    // Only ENTER-initialized slots can be inspected speculatively. A temporary used on
    // just one arm need not have any valid Value on the other arm.
    let locals = input.code.nlocals();
    if locals < 64 && (arrays | live[0]) >> locals != 0 {
        return None;
    }
    let mut reachable = reach.into_iter();
    ops.retain(|_| reachable.next().expect("one bit per instruction"));
    // If two different calls publish into the same physical window, retain their
    // bytecode-order staging. Disjoint windows only need their last exact arguments
    // when execution leaves the non-calling region.
    let (mut all_windows, mut overlapping) = (0, 0);
    for at in &ops {
        if let Inst::Imul(m) = at.ins {
            overlapping |= m.stages() & all_windows;
            all_windows |= m.stages();
        }
    }
    let mut method_count = 0;
    for at in &mut ops {
        if let Inst::Imul(m) = &mut at.ins {
            m.binding = method_count;
            m.deferred_window = m.stages() & overlapping == 0;
            method_count += 1;
        }
    }
    Some(Plan {
        ops,
        arrays,
        inputs: live[0],
        writes,
        slots: input.code.framesize(),
        locals,
    })
}
pub(super) fn plans(input: &Input<'_>) -> Vec<Plan> {
    if !input.code.has_flags(compiler::CodeFlags::JS)
        || input.code.loops().is_empty()
        || input.code.framesize() > 64
        || input.deopt
        || input.stress
        || input.profiled
    {
        return Vec::new();
    }
    let mut ranges = input.shape.loops.clone();
    ranges.sort_unstable_by_key(|r| (*r.start(), core::cmp::Reverse(*r.end())));
    let base = ranges.iter().map(|r| *r.start()).min().unwrap_or(0);
    let end = ranges.iter().map(|r| *r.end()).max().unwrap_or(0);
    // (A plan may read one instruction past its loop's last word.)
    let words = end + 1 - base.min(end);
    let mut decoded = Decoded { base, next: vec![None; words], ins: vec![None; words] };
    let mut plans = Vec::new();
    let mut next = 0;
    for r in ranges {
        let retired = input.retired_regions.binary_search(&(*r.start() as u32)).is_ok();
        let planned = if *r.start() >= next && !retired { plan(input, &mut decoded, *r.start(), *r.end()) } else { None };
        if let Some(p) = planned
        {
            next = *r.end() + 1;
            plans.push(p);
        }
    }
    plans
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Event {
    Enter,
    Policy,
    Scalar,
    View,
    Trace,
    Guard,
    Poll,
    Extent,
    Length,
    Method,
}

/// Optional statistics are attached to the rooted code record, never the guest object.
/// # Safety
/// The caller is a running activation with this K block and a verified bytecode offset.
unsafe extern "C" fn note(kbase: *const Value, pc: usize, event: Event) {
    unsafe {
        let code = vm::code::running_code_at(kbase);
        if let Some(record) = code.baseline().cast::<super::super::Record>().as_ref()
            && let Some(row) = record.js_region_counts.get(pc)
        {
            let count = &row[event as usize];
            count.set(count.get() + 1);
        }
    }
}

/// A binding of the region with `state` that failed before [`bind`] (a `length` or method
/// lookup).
///
/// # Safety
/// `state` is the region's, which the code's record keeps.
unsafe extern "C" fn rejected(state: *const super::super::RegionState) {
    // SAFETY: caller contract.
    unsafe { (*state).note_reject() };
}

/// Nonallocating, non-coercive binding. Slots and descriptors live on this activation's
/// native stack; the JS frame roots every array. No data address is retained by the JIT.
unsafe extern "C" fn bind(
    th: *mut Thread,
    base: *const Value,
    kbase: *const Value,
    inputs: u64,
    arrays: u64,
    work: *mut u64,
    float_inputs: u64,
    state: *const super::super::RegionState,
) -> u32 {
    // SAFETY: the emitter supplies the current baseline frame and a 2*framesize word area,
    // and the state of this region, which the code's record keeps.
    unsafe {
        let state = &*state;
        let header = state.header() as usize;
        let vm = vm::VmThread::from_thread_ref(th);
        let code = vm::code::running_code_at(kbase);
        let Some(engine) =
            vm::jit_api::engine(th).and_then(|e| e.as_any().downcast_ref::<crate::Engine>())
        else {
            return 0;
        };
        let Some(tier) = engine.baseline() else {
            return 0;
        };
        let counted = tier.shared.count_transitions;
        if !engine.js_region_allowed(vm, code) || tier.shared.flush_pending.get() {
            if counted {
                note(kbase, header, Event::Policy);
            }
            return 0;
        }
        let reject = |reason| {
            if counted {
                note(kbase, header, reason);
            }
            state.note_reject();
            0
        };
        let pc = code.at(header as u32);
        if (vm::hot::COUNTERS && *code.loop_counter(header as u32) == 1)
            || code
                .jit_slot(pc)
                .as_ref()
                .is_some_and(|s| s.trace && s.pc == pc)
        {
            return reject(Event::Trace);
        }
        for s in bits(inputs) {
            let value = base.add(s).read();
            let n = if value.is_int() {
                let Ok(n) = i32::try_from(value.as_int()) else {
                    return reject(Event::Scalar);
                };
                n
            } else if value.is_float() && float_inputs & (1 << s) != 0 {
                // A read-only numeric input can keep its original IEEE representation
                // in the frame, even on a guard exit. Require an exact bitwise round trip:
                // rejects -0, fractions, NaNs, infinities and out-of-range integers.
                let x = value.as_f64();
                let n = x as i32;
                if f64::from(n).to_bits() != x.to_bits() {
                    return reject(Event::Scalar);
                }
                n
            } else {
                return reject(Event::Scalar);
            };
            work.add(s).write(i64::from(n) as u64);
        }
        for s in bits(arrays) {
            let value = base.add(s).read();
            let Some(view) = buffers::typed_array(&value) else {
                return reject(Event::View);
            };
            if !buffers::is_builtin_instance(&vm.rt, value, view) {
                return reject(Event::View);
            }
            let Some((ptr, len)) = view.private_i32_span() else {
                return reject(Event::View);
            };
            if len > i32::MAX as usize {
                return reject(Event::View);
            }
            work.add(s).write(ptr.addr() as u64);
            work.add(s + code.framesize()).write(len as u64);
        }
        if counted {
            note(kbase, header, Event::Enter);
        }
        state.note_entry();
        1
    }
}
