//! Fused limb loops: a DAG of exact-int `&`, `|`, `^`, `+`, `-` and constant `<<` evaluated in
//! one pass over the limbs (jit-ir.md §2.1 "Fused big-int regions").
//!
//! Every value of the DAG is computed in two's complement over the same `n` limbs, enough for
//! every intermediate and output with one sign bit to spare, so negative operands, `~x` (an
//! `^ -1`) and differences need no special cases. Each pass reads the limbs of every input
//! at index `j` before it writes the limbs of any output at `j`: an output may reuse the
//! storage of an input (or of any value whose owner proved it dead) in place. Only the
//! requested outputs are written; intermediates stay in registers (a generated kernel) or in
//! a small stack block (the portable executor).

use core::hint::{black_box, cold_path};

use abi::Value;

use super::{BigInt, INLINE_LIMBS, Output, alloc_exact_magnitude, from_limbs, js_object, small_limbs};
use crate::layout::Gc;
use crate::numeric::{
    exact_int_add_abi, exact_int_and_abi, exact_int_lshift_abi, exact_int_or_abi, exact_int_sub_abi, exact_int_xor_abi,
};
use crate::runtime::Rt;

/// Runtime operands (the helper's value arguments).
pub const MAX_VALUES: usize = 6;
/// Operands plus constants.
pub const MAX_INPUTS: usize = 12;
/// Operations of one region.
pub const MAX_NODES: usize = 32;
/// Values a region hands back.
pub const MAX_OUTPUTS: usize = 8;

/// The operation of a node.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Op {
    /// `a & b`.
    And,
    /// `a | b`.
    Or,
    /// `a ^ b`.
    Xor,
    /// `a + b`.
    Add,
    /// `a - b`.
    Sub,
    /// `a << shift`, `1 <= shift <= 63`.
    Shl,
}

/// A node operand: a region input (operand or constant) or an earlier node.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Src {
    /// Input `k`: operand `k`, or constant `k - values`.
    Input(u8),
    /// The value of node `n`.
    Node(u8),
}

/// One operation. `b` is ignored by `Shl`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Node {
    /// What it computes.
    pub op: Op,
    /// The first operand.
    pub a: Src,
    /// The second operand.
    pub b: Src,
    /// `Shl`'s count.
    pub shift: u8,
}

/// A fused region: inputs `0..values` are the runtime operands, then `consts` (immediate
/// ints); nodes in evaluation order (operands refer to earlier nodes only); the nodes whose
/// values leave the region.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct Shape {
    /// Runtime operands.
    pub values: u8,
    /// Constant inputs (immediate ints).
    pub consts: Vec<i64>,
    /// Operations in evaluation order.
    pub nodes: Vec<Node>,
    /// The nodes the region hands back, in output order.
    pub outputs: Vec<u8>,
}

impl Shape {
    /// Inputs (operands and constants).
    pub fn inputs(&self) -> usize {
        usize::from(self.values) + self.consts.len()
    }

    /// Whether the shape is within the limits and every operand refers to an existing input
    /// or an earlier node.
    pub fn valid(&self) -> bool {
        let inputs = self.inputs();
        let ok = |src: Src, at: usize| match src {
            Src::Input(k) => usize::from(k) < inputs,
            Src::Node(n) => usize::from(n) < at,
        };
        usize::from(self.values) <= MAX_VALUES
            && inputs <= MAX_INPUTS
            && !self.nodes.is_empty()
            && self.nodes.len() <= MAX_NODES
            && !self.outputs.is_empty()
            && self.outputs.len() <= MAX_OUTPUTS
            && self.outputs.iter().all(|&o| usize::from(o) < self.nodes.len())
            && self.nodes.iter().enumerate().all(|(at, node)| {
                ok(node.a, at)
                    && (node.op == Op::Shl || ok(node.b, at))
                    && (node.op != Op::Shl || (1..64).contains(&node.shift))
            })
    }
}


/// One segment of a limb loop: `limbs` limbs (possibly none), then input `input` reads its
/// sign extension at `pad` from there on, unless `input` is [`END`] (the last segment).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Event {
    /// Limbs of the segment.
    pub limbs: u64,
    /// The input switching to its sign extension after the segment, or [`END`].
    pub input: u64,
    /// That input's next limbs (at least as many as the segments after this one take).
    pub pad: *const u64,
}

/// [`Event::input`] of the last segment.
pub const END: u64 = u64::MAX;

/// What a kernel runs on: where each input's first limb is, where each output's goes, and the
/// segments. A kernel runs the whole limb loop in one call: every carry (`+`: 0, `-`: no
/// borrow) and previous shifted limb (0) starts fresh; segment `s` reads `events[s].limbs`
/// limbs at every input's pointer and writes as many at every output's, each pointer advancing,
/// then switches input `events[s].input` to `events[s].pad`, until the segment whose input is
/// [`END`]. Each input limb `j` is read before any output limb `j` is written.
#[repr(C)]
#[derive(Debug)]
pub struct Lanes {
    /// The first limb of each input.
    pub inputs: [*const u64; MAX_INPUTS],
    /// Where the first limb of each output goes.
    pub outputs: [*mut u64; MAX_OUTPUTS],
    /// The segments: one per input shorter than the loop, then the last.
    pub events: [Event; MAX_INPUTS + 1],
}

/// A generated limb loop for one [`Shape`] (see [`Lanes`]).
pub type Kernel = unsafe extern "C" fn(lanes: *const Lanes);

/// Sign extension past an input's own limbs: enough for any limb loop.
static ZEROS: [u64; INLINE_LIMBS] = [0; INLINE_LIMBS];
static ONES: [u64; INLINE_LIMBS] = [u64::MAX; INLINE_LIMBS];

/// The bit length of a magnitude (its top limb is nonzero, but for the empty zero).
fn bit_length(words: &[u64]) -> u64 {
    match words.last() {
        Some(&top) if top != 0 => (words.len() as u64 - 1) * 64 + u64::from(64 - top.leading_zeros()),
        _ => {
            cold_path();
            words
                .iter()
                .rposition(|&w| w != 0)
                .map_or(0, |top| top as u64 * 64 + u64::from(64 - words[top].leading_zeros()))
        }
    }
}

/// `-2^bits <= -m`: the bit length of `m - 1`.
#[cold]
fn negative_bits(m: &[u64]) -> u64 {
    // `m - 1` differs from `m` only up to its lowest set limb.
    let low = m.iter().position(|&w| w != 0).unwrap_or(0);
    let top = m.len() - 1;
    if low < top {
        return bit_length(m);
    }
    // Only the top limb is nonzero: `m - 1` is that limb minus one, then all ones below.
    let high = m[top] - 1;
    if high != 0 {
        top as u64 * 64 + u64::from(64 - high.leading_zeros())
    } else {
        top as u64 * 64
    }
}

/// Two's complement of the magnitude in `m` in place (the sign extension is ones).
fn negate(m: &mut [u64]) {
    let mut carry = true;
    for w in m {
        let (v, c) = (!*w).overflowing_add(u64::from(carry));
        *w = v;
        carry = c;
    }
}

/// A [`Shape`] with what each run needs worked out once.
#[derive(Debug)]
pub struct Compiled {
    /// The region.
    pub shape: Shape,
    /// JavaScript `BigInt`s (operands and results), not Python ints.
    pub js: bool,
    /// The most bits a path from an input to a node adds (`+`/`-` one, `<<` its count): no
    /// value exceeds the widest input by more.
    growth: u64,
    /// The constant inputs.
    consts: [Value; MAX_INPUTS],
}

impl Compiled {
    /// `None` for an invalid shape or a constant beyond the immediate range (JavaScript
    /// regions take every operand as a value).
    pub fn new(shape: Shape, js: bool) -> Option<Self> {
        if js && !shape.consts.is_empty() {
            return None;
        }
        if !shape.valid() {
            return None;
        }
        let mut consts = [Value::NONE; MAX_INPUTS];
        for (slot, &c) in consts.iter_mut().zip(&shape.consts) {
            *slot = Value::int(c)?;
        }
        let mut path = [0_u64; MAX_NODES];
        let of = |src: Src, path: &[u64; MAX_NODES]| match src {
            Src::Input(_) => 0,
            Src::Node(n) => path[usize::from(n)],
        };
        for (at, node) in shape.nodes.iter().enumerate() {
            let from = of(node.a, &path).max(of(node.b, &path));
            path[at] = from
                + match node.op {
                    Op::Add | Op::Sub => 1,
                    Op::Shl => u64::from(node.shift),
                    Op::And | Op::Or | Op::Xor => 0,
                };
        }
        let growth = path.iter().copied().max().unwrap_or(0);
        Some(Self { shape, js, growth, consts })
    }
}

/// A placeholder value: no object, so never a donor and nothing for the collector.
pub const EMPTY: Value = Value::from_bits(0);

/// What a site keeps from one run of its region to the next.
#[derive(Debug)]
pub struct State {
    /// The values the last successful run handed back (one per output): the owner keeps them
    /// rooted, so a later run may take their storage.
    pub out: [Value; MAX_OUTPUTS],
    /// The outputs in `out` the last run made for itself (fresh or donated inline magnitudes
    /// of at least three limbs no one else had); the others may be an operand itself (the
    /// interpreter's kernels hand back `x & x`) or an immediate.
    owned: u8,
    /// Per owned output: the limbs its slot holds.
    slots: [u32; MAX_OUTPUTS],
    /// `out`, `owned` and `slots` of the run before the last when the last was a
    /// [`Donors::tagged`] run (else nothing owned): rooted by the owner like `out`.
    pub prev_out: [Value; MAX_OUTPUTS],
    prev_owned: u8,
    prev_slots: [u32; MAX_OUTPUTS],
    /// The kernel's arguments, reused by every run.
    lanes: Lanes,
}

impl State {
    /// Nothing handed back yet.
    pub const fn new() -> Self {
        let event = Event { limbs: 0, input: END, pad: core::ptr::null() };
        Self {
            out: [EMPTY; MAX_OUTPUTS],
            owned: 0,
            slots: [0; MAX_OUTPUTS],
            prev_out: [EMPTY; MAX_OUTPUTS],
            prev_owned: 0,
            prev_slots: [0; MAX_OUTPUTS],
            lanes: Lanes {
                inputs: [core::ptr::null(); MAX_INPUTS],
                outputs: [core::ptr::null_mut(); MAX_OUTPUTS],
                events: [event; MAX_INPUTS + 1],
            },
        }
    }

    /// A successful run's results: `owned` and `slots` as for the fields.
    fn commit(&mut self, donors: Donors, results: [Value; MAX_OUTPUTS], owned: u8, slots: [u32; MAX_OUTPUTS]) {
        if donors.tagged {
            self.prev_out = self.out;
            self.prev_owned = self.owned;
            self.prev_slots = self.slots;
        } else {
            self.prev_out = [EMPTY; MAX_OUTPUTS];
            self.prev_owned = 0;
        }
        self.out = results;
        self.owned = owned;
        self.slots = slots;
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// The inputs as [`run`] decodes them: limbs (a magnitude until the limb loop takes the two's
/// complement of the negative ones) and length per input.
struct Inputs {
    /// Inputs `0..count`.
    count: usize,
    ptr: [*const u64; MAX_INPUTS],
    len: [usize; MAX_INPUTS],
    /// Bit `k`: input `k` is negative.
    negative: u32,
}

/// The values a run may take the storage of (see [`run`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Donors {
    /// The loop body's copy of the region: a successful run keeps the last run's results as
    /// [`State::prev_out`] (any other run forgets them).
    pub tagged: bool,
    /// Bit `o`: `state.out[o]` is dead.
    pub last: u8,
    /// Bit `o`: `state.prev_out[o]` is dead (disjoint from `last`).
    pub before: u8,
}

/// Runs the region on `args` into `state.out` (one value per output): exact ints only,
/// nothing observing allocations. Output `o` may take the storage of `state.out[o]` when bit
/// `o` of `donors.last` is set and the last run made that value for itself, else of
/// `state.prev_out[o]` when bit `o` of `donors.before` is set, the run before the last made it
/// for itself, and it is none of `args` and none of `state.out` (a later run may have handed
/// it back again). `false` (nothing written, `state` untouched, no exception pending) asks the
/// caller to replay the original operations.
///
/// # Safety
/// The values are live and rooted; `state.out` and `state.prev_out` stay rooted through the
/// call, and every value `donors` names is referenced by nothing that is used again.
pub unsafe fn run(
    rt: &mut Rt,
    compiled: &Compiled,
    kernel: Option<Kernel>,
    state: &mut State,
    donors: Donors,
    args: &[Value],
) -> bool {
    let shape = &compiled.shape;
    let values = args.len();
    debug_assert!(values == usize::from(shape.values));
    let mut small = [[0_u64; 2]; MAX_INPUTS];
    let mut ins = Inputs {
        count: shape.inputs(),
        ptr: [core::ptr::null(); MAX_INPUTS],
        len: [0; MAX_INPUTS],
        negative: 0,
    };
    let mut widest = 0;
    let mut wide = false;
    for k in 0..ins.count {
        let value = if k < values { args[k] } else { compiled.consts[k - values] };
        let decoded = if compiled.js {
            let Some(object) = js_object(value) else {
                return false;
            };
            // SAFETY: `value` roots the immutable, non-moving payload.
            unsafe { &*object.as_ptr() }.limbs(&mut small[k])
        } else if value.is_int() {
            Some(small_limbs(i128::from(value.as_int()), &mut small[k]))
        } else if let Some(object) = Gc::<BigInt>::exact(value) {
            // SAFETY: as above.
            unsafe { &*object.as_ptr() }.limbs(&mut small[k])
        } else {
            // Not an exact int: the operators decide.
            return false;
        };
        let Some((neg, words)) = decoded else {
            // Arbitrary precision.
            wide = true;
            continue;
        };
        ins.ptr[k] = words.as_ptr();
        ins.len[k] = words.len();
        widest = widest.max(if neg { negative_bits(words) } else { bit_length(words) });
        ins.negative |= u32::from(neg) << k;
    }
    if rt.heap().alloc_observed() {
        return false;
    }
    let output = if compiled.js {
        // Results take the operands' (guarded) primitive type.
        match args.first().copied().and_then(js_object) {
            Some(object) => Output::Js(object.ty()),
            None => return false,
        }
    } else {
        Output::Python
    };
    // One spare bit for the sign.
    let bits = widest + compiled.growth + 1;
    if !wide && bits <= 128 {
        // Every value of the region fits an `i128`.
        return on_i128(rt, compiled, output, state, donors, &ins);
    }
    let n = bits.div_ceil(64) as usize;
    if wide || n > INLINE_LIMBS {
        // Arbitrary precision: a JavaScript region replays such sizes through its own
        // operators.
        return !compiled.js && generic(rt, shape, args, state, donors);
    }
    // Negative operands in two's complement: scratch copies in place, objects' limbs copied.
    let mut copy = 0;
    let mut rest = ins.negative;
    while rest != 0 {
        let k = rest.trailing_zeros() as usize;
        rest &= rest - 1;
        if core::ptr::eq(ins.ptr[k], small[k].as_ptr()) {
            negate(&mut small[k][..ins.len[k]]);
        } else {
            copy |= 1 << k;
        }
    }
    if copy != 0 {
        with_negatives(rt, compiled, output, kernel, state, donors, args, n, ins, copy)
    } else {
        limbs(rt, compiled, output, kernel, state, donors, args, n, &ins)
    }
}

/// The region on `i128`s: every operand fits within `128 - growth - 1` bits, so every value
/// it computes fits too (no limb loop, no slots).
fn on_i128(rt: &mut Rt, compiled: &Compiled, output: Output, state: &mut State, donors: Donors, ins: &Inputs) -> bool {
    let shape = &compiled.shape;
    let mut v = [0_i128; MAX_INPUTS];
    for k in 0..ins.count {
        // SAFETY: each input's `len <= 2` limbs are readable.
        let m = unsafe {
            match ins.len[k] {
                0 => 0,
                1 => u128::from(*ins.ptr[k]),
                _ => u128::from(*ins.ptr[k]) | u128::from(*ins.ptr[k].add(1)) << 64,
            }
        };
        // `m <= 2^127`; `-2^127` wraps onto itself.
        v[k] = if ins.negative & (1 << k) != 0 { (m as i128).wrapping_neg() } else { m as i128 };
    }
    let mut node = [core::mem::MaybeUninit::<i128>::uninit(); MAX_NODES];
    for (at, op) in shape.nodes.iter().enumerate() {
        // A valid shape reads only inputs and earlier nodes.
        let get = |src: Src, node: &[core::mem::MaybeUninit<i128>; MAX_NODES]| match src {
            Src::Input(k) => v[usize::from(k)],
            // SAFETY: an earlier node, written above.
            Src::Node(n) => unsafe { node[usize::from(n)].assume_init() },
        };
        let (a, b) = (get(op.a, &node), get(op.b, &node));
        node[at].write(match op.op {
            Op::And => a & b,
            Op::Or => a | b,
            Op::Xor => a ^ b,
            Op::Add => a.wrapping_add(b),
            Op::Sub => a.wrapping_sub(b),
            Op::Shl => a.wrapping_shl(u32::from(op.shift)),
        });
    }
    // The native stack roots the results across allocations.
    let mut results = [EMPTY; MAX_OUTPUTS];
    let mut ok = true;
    for (o, &at) in shape.outputs.iter().enumerate() {
        // SAFETY: every node was written above.
        match output.word(rt, unsafe { node[usize::from(at)].assume_init() }) {
            Ok(value) => results[o] = value,
            Err(_) => {
                rt.clear_exception();
                ok = false;
                break;
            }
        }
    }
    if ok {
        state.commit(donors, results, 0, [0; MAX_OUTPUTS]);
    }
    black_box(&results);
    ok
}

/// [`limbs`] with the negative operands' two's complement copies.
#[cold]
#[expect(clippy::too_many_arguments, reason = "the state `run` gathered")]
fn with_negatives(
    rt: &mut Rt,
    compiled: &Compiled,
    output: Output,
    kernel: Option<Kernel>,
    state: &mut State,
    donors: Donors,
    args: &[Value],
    n: usize,
    mut ins: Inputs,
    copy: u32,
) -> bool {
    // Copies on the stack while they fit, else on the heap; each stays put once made.
    const STACK: usize = 256;
    let mut stack = [core::mem::MaybeUninit::<u64>::uninit(); STACK];
    let mut used = 0;
    let mut copies: Vec<Vec<u64>> = Vec::new();
    for k in 0..ins.count {
        if copy & (1 << k) != 0 {
            // SAFETY: `ptr[k]` holds `len[k]` limbs of a rooted operand.
            let magnitude = unsafe { core::slice::from_raw_parts(ins.ptr[k], ins.len[k]) };
            if used + magnitude.len() <= STACK {
                let mut carry = true;
                for (slot, &w) in stack[used..].iter_mut().zip(magnitude) {
                    let (v, c) = (!w).overflowing_add(u64::from(carry));
                    slot.write(v);
                    carry = c;
                }
                ins.ptr[k] = stack[used].as_ptr();
                used += magnitude.len();
            } else {
                let mut copy = magnitude.to_vec();
                negate(&mut copy);
                ins.ptr[k] = copy.as_ptr();
                copies.push(copy);
            }
        }
    }
    limbs(rt, compiled, output, kernel, state, donors, args, n, &ins)
}

/// The limb loop over `n` limbs and the results it leaves.
#[expect(clippy::too_many_arguments, reason = "the state `run` gathered")]
fn limbs(
    rt: &mut Rt,
    compiled: &Compiled,
    output: Output,
    kernel: Option<Kernel>,
    state: &mut State,
    donors: Donors,
    args: &[Value],
    n: usize,
    ins: &Inputs,
) -> bool {
    let shape = &compiled.shape;
    let object_of = |v: Value| if compiled.js { js_object(v) } else { Gc::<BigInt>::exact(v) };
    // Destinations: a donor's slot, a fresh magnitude, or (for at most two limbs) the stack.
    let outputs = shape.outputs.len();
    // The native stack roots the results across allocations.
    let mut results = [EMPTY; MAX_OUTPUTS];
    let mut stack_out = [[0_u64; 2]; MAX_OUTPUTS];
    let mut object: [Option<Gc<BigInt>>; MAX_OUTPUTS] = [None; MAX_OUTPUTS];
    let mut slots = state.slots;
    let lanes = &mut state.lanes;
    if n < 3 {
        for o in 0..outputs {
            lanes.outputs[o] = stack_out[o].as_mut_ptr();
        }
    } else {
        // A run's own outputs are distinct objects, and a value from the run before the last
        // is none of the last run's: each donor is taken at most once.
        let last = donors.last & state.owned;
        let before = donors.before & state.prev_owned & !last;
        for o in 0..outputs {
            let bit = 1 << o;
            let donor = if last & bit != 0 && slots[o] as usize >= n {
                Some(state.out[o])
            } else if before & bit != 0
                && state.prev_slots[o] as usize >= n
                && !args.contains(&state.prev_out[o])
                && !state.out[..outputs].contains(&state.prev_out[o])
            {
                slots[o] = state.prev_slots[o];
                Some(state.prev_out[o])
            } else {
                None
            };
            if let Some(value) = donor
                && let Some(donor) = object_of(value)
            {
                object[o] = Some(donor);
                results[o] = value;
                // SAFETY: the caller gave up every reference to it and `n` limbs fit its
                // slot; inputs are only read through raw pointers below.
                lanes.outputs[o] = unsafe { BigInt::owned_words_mut(donor, n) }.as_mut_ptr();
                continue;
            }
            let ty = output.ty(rt);
            let fresh = if compiled.js {
                alloc_exact_magnitude::<true>(rt, ty, false, n)
            } else {
                alloc_exact_magnitude::<false>(rt, ty, false, n)
            };
            let Ok((value, words)) = fresh else {
                rt.clear_exception();
                black_box(&results);
                return false;
            };
            lanes.outputs[o] = words.as_mut_ptr();
            results[o] = value;
            object[o] = object_of(value);
            slots[o] = object[o]
                // SAFETY: fresh, so exclusively ours.
                .and_then(|obj| unsafe { BigInt::owned_magnitude_meta(obj) })
                .map_or(0, |(_, _, slot)| slot as u32);
        }
    }
    // The heap moves nothing, so every pointer above stays valid through the allocations:
    // the operands, donors and fresh results are rooted.

    // Segments: the inputs shorter than the loop by length, each then reading its sign
    // extension.
    let mut order = [0_u8; MAX_INPUTS];
    let mut short = 0;
    for k in 0..ins.count {
        let len = ins.len[k];
        if len < n {
            let mut at = short;
            while at > 0 && ins.len[usize::from(order[at - 1])] > len {
                order[at] = order[at - 1];
                at -= 1;
            }
            order[at] = k as u8;
            short += 1;
        }
    }
    let mut done = 0;
    for (event, &k) in lanes.events.iter_mut().zip(&order[..short]) {
        let k = usize::from(k);
        let pad = if ins.negative & (1 << k) != 0 { &ONES } else { &ZEROS };
        *event = Event { limbs: (ins.len[k] - done) as u64, input: k as u64, pad: pad.as_ptr() };
        done = ins.len[k];
    }
    lanes.events[short] = Event { limbs: (n - done) as u64, input: END, pad: core::ptr::null() };
    lanes.inputs = ins.ptr;
    match kernel {
        // SAFETY: the kernel was generated for `shape`; every input is readable and every
        // output writable for `n` limbs, the sign extension past an input's own limbs
        // included (`n <= INLINE_LIMBS`).
        Some(kernel) => unsafe { kernel(lanes) },
        // SAFETY: as for the kernel.
        None => unsafe { portable(shape, lanes) },
    }

    // Results: sign from the top limb, magnitudes in place, small values canonical.
    let mut pending = 0_u32;
    let mut owned = 0_u8;
    for o in 0..outputs {
        // SAFETY: the output holds `n` initialized limbs no reference aliases.
        let words = unsafe { core::slice::from_raw_parts_mut(lanes.outputs[o], n) };
        let negative = words[n - 1] >> 63 != 0;
        if negative {
            // Two's complement back to the magnitude.
            negate(words);
        }
        let mut len = n;
        while len > 0 && words[len - 1] == 0 {
            len -= 1;
        }
        match object[o] {
            Some(obj) if len >= 3 => {
                // SAFETY: exclusively owned (fresh or donated), `3 <= len <= n <= slot`, and
                // the top limb is nonzero.
                unsafe { BigInt::set_owned_magnitude(obj, negative, len) };
                owned |= 1 << o;
            }
            Some(obj) => {
                // A small value from a slot: the kernel has written the slots (a donor's old
                // value is gone), so nothing from here on may fail and ask for a replay. An
                // immediate, else the slot itself rewritten in place, allocates nothing.
                let (lo, hi) = (words[0], if len > 1 { words[1] } else { 0 });
                let immediate = (!compiled.js && hi == 0 && lo <= i64::MAX as u64)
                    .then(|| Value::int(if negative { -(lo as i64) } else { lo as i64 }))
                    .flatten();
                results[o] = match immediate {
                    Some(value) => value,
                    None => {
                        // SAFETY: exclusively owned (fresh or donated) with a slot of at least
                        // three limbs; nothing reads its old payload any more.
                        unsafe { BigInt::set_owned_small(obj, negative, lo, hi) };
                        results[o]
                    }
                };
            }
            None => {
                // At most two limbs on the stack (`n < 3`: no slot was written, so a failed
                // allocation may still ask for a replay): built below.
                let mut small = [0; 2];
                small[..len].copy_from_slice(&words[..len]);
                stack_out[o] = small;
                results[o] = EMPTY;
                pending |= (1 | u32::from(negative) << 1 | (len as u32) << 2) << (4 * o);
            }
        }
    }
    if pending != 0 {
        for o in 0..outputs {
            let p = pending >> (4 * o) & 0xf;
            if p & 1 == 0 {
                continue;
            }
            let words = stack_out[o];
            let len = (p >> 2) as usize;
            let ty = output.ty(rt);
            let small = if compiled.js {
                from_limbs::<true>(rt, ty, p & 2 != 0, &words[..len])
            } else {
                from_limbs::<false>(rt, ty, p & 2 != 0, &words[..len])
            };
            match small {
                Ok(value) => results[o] = value,
                Err(_) => {
                    rt.clear_exception();
                    black_box(&results);
                    return false;
                }
            }
        }
    }
    state.commit(donors, results, owned, slots);
    black_box(&results);
    true
}

/// The operations one by one through the interpreter's kernels: for operands or results the
/// limb loop does not take (arbitrary-precision ints).
fn generic(
    rt: &mut Rt,
    shape: &Shape,
    args: &[Value],
    state: &mut State,
    donors: Donors,
) -> bool {
    let mut nodes = [EMPTY; MAX_NODES];
    let ok = (|| {
        for (at, node) in shape.nodes.iter().enumerate() {
            let get = |src: Src, nodes: &[Value; MAX_NODES]| match src {
                Src::Input(k) => match usize::from(k).checked_sub(usize::from(shape.values)) {
                    None => Some(args[usize::from(k)]),
                    Some(c) => Value::int(shape.consts[c]),
                },
                Src::Node(n) => Some(nodes[usize::from(n)]),
            };
            let a = get(node.a, &nodes)?;
            let b = if node.op == Op::Shl { Value::int(i64::from(node.shift))? } else { get(node.b, &nodes)? };
            // The interpreter's exact-int kernels (the operands are exact ints).
            let bits = match node.op {
                Op::And => exact_int_and_abi(rt, a, b),
                Op::Or => exact_int_or_abi(rt, a, b),
                Op::Xor => exact_int_xor_abi(rt, a, b),
                Op::Add => exact_int_add_abi(rt, a, b),
                Op::Sub => exact_int_sub_abi(rt, a, b),
                Op::Shl => exact_int_lshift_abi(rt, a, b),
            };
            let v = Value::from_bits(bits);
            if v == Value::ERR || v == Value::UNBOUND {
                rt.clear_exception();
                return None;
            }
            nodes[at] = v;
        }
        Some(())
    })()
    .is_some();
    if ok {
        let mut results = [EMPTY; MAX_OUTPUTS];
        for (o, &node) in shape.outputs.iter().enumerate() {
            results[o] = nodes[usize::from(node)];
        }
        state.commit(donors, results, 0, [0; MAX_OUTPUTS]);
    }
    black_box(&nodes);
    ok
}


/// The portable executor (any target): [`Kernel`]'s contract, a block of limbs at a time.
///
/// # Safety
/// As for a [`Kernel`] generated for `shape`.
pub unsafe fn portable(shape: &Shape, lanes: &Lanes) {
    const BLOCK: usize = 32;
    let mut block = [[0_u64; BLOCK]; MAX_NODES];
    let mut input = [[0_u64; BLOCK]; MAX_INPUTS];
    let inputs = shape.inputs();
    // `+`: the carry in; `-`: no borrow (the AArch64 C flag); `<<`: the previous operand limb.
    let mut carry = [false; MAX_NODES];
    let mut prev = [0_u64; MAX_NODES];
    for (at, node) in shape.nodes.iter().enumerate() {
        carry[at] = node.op == Op::Sub;
    }
    let mut src = lanes.inputs;
    let mut out = lanes.outputs;
    for event in &lanes.events {
        let mut count = event.limbs as usize;
        while count > 0 {
            let len = count.min(BLOCK);
            // Every input is read before any output is written (an output may be an input's
            // slot).
            for k in 0..inputs {
                for (i, w) in input[k][..len].iter_mut().enumerate() {
                    // SAFETY: the segment's limbs are readable at each input.
                    *w = unsafe { src[k].add(i).read() };
                }
                // SAFETY: as above (one past the block at most).
                src[k] = unsafe { src[k].add(len) };
            }
            for (at, node) in shape.nodes.iter().enumerate() {
                // Operands are inputs or earlier nodes: never the destination.
                let (head, tail) = block.split_at_mut(at);
                let dst = &mut tail[0][..len];
                let pick = |src: Src| -> &[u64; BLOCK] {
                    match src {
                        Src::Input(k) => &input[usize::from(k)],
                        Src::Node(n) => &head[usize::from(n)],
                    }
                };
                let (a, b) = (pick(node.a), pick(node.b));
                match node.op {
                    Op::And => dst.iter_mut().zip(a).zip(b).for_each(|((d, x), y)| *d = x & y),
                    Op::Or => dst.iter_mut().zip(a).zip(b).for_each(|((d, x), y)| *d = x | y),
                    Op::Xor => dst.iter_mut().zip(a).zip(b).for_each(|((d, x), y)| *d = x ^ y),
                    Op::Add => {
                        let mut c = carry[at];
                        for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
                            let (s, c1) = x.overflowing_add(*y);
                            let (s, c2) = s.overflowing_add(u64::from(c));
                            *d = s;
                            c = c1 | c2;
                        }
                        carry[at] = c;
                    }
                    Op::Sub => {
                        let mut borrow = !carry[at];
                        for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
                            let (s, b1) = x.overflowing_sub(*y);
                            let (s, b2) = s.overflowing_sub(u64::from(borrow));
                            *d = s;
                            borrow = b1 | b2;
                        }
                        carry[at] = !borrow;
                    }
                    Op::Shl => {
                        let k = u32::from(node.shift);
                        let mut p = prev[at];
                        for (d, x) in dst.iter_mut().zip(a) {
                            *d = x << k | p >> (64 - k);
                            p = *x;
                        }
                        prev[at] = p;
                    }
                }
            }
            for (o, &node) in shape.outputs.iter().enumerate() {
                for (i, w) in block[usize::from(node)][..len].iter().enumerate() {
                    // SAFETY: the segment's limbs are writable at each output.
                    unsafe { out[o].add(i).write(*w) };
                }
                // SAFETY: as above.
                out[o] = unsafe { out[o].add(len) };
            }
            count -= len;
        }
        if event.input == END {
            break;
        }
        debug_assert!(event.input < inputs as u64);
        src[event.input as usize] = event.pad;
    }
}
