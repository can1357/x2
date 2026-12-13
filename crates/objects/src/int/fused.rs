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

use core::hint::black_box;

use abi::Value;

use super::{BigInt, INLINE_LIMBS, Output, alloc_exact_magnitude, exact_limbs, from_limbs, js_object};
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

/// The state a kernel runs on: where each input's and output's next limb is, and each node's
/// carry (`Add`: the carry in; `Sub`: the AArch64 C flag, 1 for no borrow) and previous
/// operand limb (`Shl`). A kernel processes `count >= 1` limbs, reading `inputs[k][0..count]`
/// and writing `outputs[o][0..count]`, and leaves `carry` and `prev` for the next limbs; it
/// does not advance the pointers.
#[repr(C)]
#[derive(Debug)]
pub struct Lanes {
    /// The next limb of each input.
    pub inputs: [*const u64; MAX_INPUTS],
    /// Where the next limb of each output goes.
    pub outputs: [*mut u64; MAX_OUTPUTS],
    /// Per node: `Add`'s carry, `Sub`'s C flag.
    pub carry: [u64; MAX_NODES],
    /// Per node: `Shl`'s previous operand limb.
    pub prev: [u64; MAX_NODES],
}

/// A generated limb loop for one [`Shape`] (see [`Lanes`]).
pub type Kernel = unsafe extern "C" fn(lanes: *mut Lanes, count: usize);

/// A Python region runs its operations one by one through the interpreter's kernels when
/// that costs less than setting up the limb loop: about `SETUP` instructions against
/// `PER_OPERATION` plus about one per limb for each operation (measured on arm64).
const SETUP: usize = 1400;
const PER_OPERATION: usize = 150;

/// Limbs of sign extension past an input's own limbs: a segment reading one is at most this
/// long.
const PAD: usize = 512;
static ZEROS: [u64; PAD] = [0; PAD];
static ONES: [u64; PAD] = [u64::MAX; PAD];

fn bit_length(words: &[u64]) -> u64 {
    words
        .iter()
        .rposition(|&w| w != 0)
        .map_or(0, |top| top as u64 * 64 + u64::from(64 - words[top].leading_zeros()))
}

/// `-2^bits <= -m`: the bit length of `m - 1`.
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

/// Two's complement of the magnitude `m`, in `m.len()` limbs (the sign extension is ones).
fn negate_into(m: &[u64], out: &mut Vec<u64>) {
    out.clear();
    let mut carry = true;
    for &w in m {
        let (v, c) = (!w).overflowing_add(u64::from(carry));
        out.push(v);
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
    /// The nodes with state across limbs: `(node, carry before the first limb)` for `+`/`-`
    /// (`Shl`'s previous limb starts at 0, its carry is unused).
    stateful: Vec<(u8, u64)>,
}

impl Lanes {
    /// An idle state for [`run`] to reuse: each run sets what it reads.
    pub const fn new() -> Self {
        Self {
            inputs: [core::ptr::null(); MAX_INPUTS],
            outputs: [core::ptr::null_mut(); MAX_OUTPUTS],
            carry: [0; MAX_NODES],
            prev: [0; MAX_NODES],
        }
    }
}

impl Default for Lanes {
    fn default() -> Self {
        Self::new()
    }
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
        let mut stateful = Vec::new();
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
            if matches!(node.op, Op::Add | Op::Sub | Op::Shl) {
                stateful.push((at as u8, u64::from(node.op == Op::Sub)));
            }
        }
        let growth = path.iter().copied().max().unwrap_or(0);
        Some(Self { shape, js, growth, consts, stateful })
    }
}

/// A placeholder value: no object, so never a donor and nothing for the collector.
pub const EMPTY: Value = Value::from_bits(0);

/// Runs the region on `args` into `out` (one value per output): exact ints only, nothing
/// observing allocations. `donors[o]` is a dead value whose storage output `o` may take (or
/// [`EMPTY`]). On success, bit `o` of the result is set when output `o` is an inline
/// magnitude no one else references (fresh or donated: a later run may take it as a donor);
/// outputs from the interpreter's kernels may be an operand itself. `None` (nothing written,
/// no exception pending) asks the caller to replay the original operations.
///
/// # Safety
/// Each donor is exclusively owned by the caller: no reference to it is used again, and it
/// stays rooted for the duration of the call. The values are live and rooted.
pub unsafe fn run(
    rt: &mut Rt,
    compiled: &Compiled,
    kernel: Option<Kernel>,
    lanes: &mut Lanes,
    args: &[Value],
    donors: &[Value; MAX_OUTPUTS],
    out: &mut [Value; MAX_OUTPUTS],
) -> Option<u8> {
    let shape = &compiled.shape;
    let values = args.len();
    debug_assert!(values == usize::from(shape.values));
    if let Some(ok) = words(rt, compiled, args, out) {
        return ok.then_some(0);
    }
    let inputs = shape.inputs();
    let mut small = [[0_u64; 2]; MAX_INPUTS];
    let mut ptr = [core::ptr::null::<u64>(); MAX_INPUTS];
    let mut len = [0_usize; MAX_INPUTS];
    let mut negative = 0_u32;
    // Negative operands whose limbs are an object's (copied negated before the loop).
    let mut copy = 0_u32;
    let mut widest = 0;
    let mut wide = false;
    for k in 0..inputs {
        let value = if k < values { args[k] } else { compiled.consts[k - values] };
        let decoded = if compiled.js {
            match js_object(value) {
                // SAFETY: `value` roots the immutable, non-moving payload.
                Some(object) => unsafe { &*object.as_ptr() }.limbs(&mut small[k]),
                None => return None,
            }
        } else if value.is_int() || value.is_bigint() {
            exact_limbs(&value, &mut small[k])
        } else {
            // Not an exact int: the operators decide.
            return None;
        };
        let Some((neg, words)) = decoded else {
            // Arbitrary precision.
            wide = true;
            continue;
        };
        ptr[k] = words.as_ptr();
        len[k] = words.len();
        let bits = if neg { negative_bits(words) } else { bit_length(words) };
        widest = widest.max(bits);
        if neg {
            negative |= 1 << k;
            if core::ptr::eq(ptr[k], small[k].as_ptr()) {
                // Already a scratch copy: two's complement in place.
                let mut carry = true;
                for w in &mut small[k][..len[k]] {
                    let (v, c) = (!*w).overflowing_add(u64::from(carry));
                    *w = v;
                    carry = c;
                }
            } else {
                copy |= 1 << k;
            }
        }
    }
    if rt.heap().alloc_observed() {
        return None;
    }
    // One spare bit for the sign.
    let n = (widest + compiled.growth + 1).div_ceil(64) as usize;
    // The native stack roots the results across allocations (the caller roots the rest).
    let mut results = [EMPTY; MAX_OUTPUTS];
    let output = if compiled.js {
        // Results take the operands' (guarded) primitive type.
        match args.first().copied().and_then(js_object) {
            Some(object) => Output::Js(object.ty()),
            None => return None,
        }
    } else {
        Output::Python
    };
    let ok = if wide || n > INLINE_LIMBS {
        // JavaScript replays such sizes through its own operators.
        (!compiled.js && generic(rt, shape, args, &mut results)).then_some(0)
    } else if !compiled.js && (n + PER_OPERATION) * shape.nodes.len() < SETUP {
        // Too little work for the limb loop's setup to pay off.
        generic(rt, shape, args, &mut results).then_some(0)
    } else if copy != 0 {
        with_negatives(rt, compiled, output, (kernel, lanes), donors, &mut results, n, ptr, &len, (copy, negative))
    } else {
        limbs(rt, compiled, output, (kernel, lanes), donors, &mut results, n, &ptr, &len, negative)
    };
    if ok.is_some() {
        *out = results;
    }
    black_box(&results);
    ok
}

/// The region on `i128`s when every operand is one and no value it computes can leave the
/// range (the common case of operands within two limbs): no limb loop, no slots. `None`
/// when an operand is wider.
fn words(rt: &mut Rt, compiled: &Compiled, args: &[Value], out: &mut [Value; MAX_OUTPUTS]) -> Option<bool> {
    let shape = &compiled.shape;
    let values = args.len();
    let mut v = [0_i128; MAX_INPUTS + MAX_NODES];
    let mut widest = 0;
    for k in 0..shape.inputs() {
        let x = if k >= values {
            i128::from(shape.consts[k - values])
        } else {
            let value = args[k];
            if compiled.js {
                // A non-BigInt operand declines in `run`.
                js_object(value)?.inline()?
            } else if value.is_int() {
                i128::from(value.as_int())
            } else {
                Gc::<BigInt>::exact(value)?.inline()?
            }
        };
        v[k] = x;
        widest = widest.max(128 - (if x < 0 { !x } else { x }).leading_zeros());
    }
    // One spare bit for the sign: every node fits.
    if u64::from(widest) + compiled.growth + 1 > 128 {
        return None;
    }
    if rt.heap().alloc_observed() {
        return Some(false);
    }
    for (at, node) in shape.nodes.iter().enumerate() {
        let get = |src: Src, v: &[i128; MAX_INPUTS + MAX_NODES]| match src {
            Src::Input(k) => v[usize::from(k)],
            Src::Node(n) => v[MAX_INPUTS + usize::from(n)],
        };
        let (a, b) = (get(node.a, &v), get(node.b, &v));
        v[MAX_INPUTS + at] = match node.op {
            Op::And => a & b,
            Op::Or => a | b,
            Op::Xor => a ^ b,
            Op::Add => a.wrapping_add(b),
            Op::Sub => a.wrapping_sub(b),
            Op::Shl => a.wrapping_shl(u32::from(node.shift)),
        };
    }
    let output = if compiled.js {
        Output::Js(js_object(args[0])?.ty())
    } else {
        Output::Python
    };
    // The native stack roots the results across allocations.
    let mut results = [EMPTY; MAX_OUTPUTS];
    let mut ok = true;
    for (o, &node) in shape.outputs.iter().enumerate() {
        match output.word(rt, v[MAX_INPUTS + usize::from(node)]) {
            Ok(value) => results[o] = value,
            Err(_) => {
                rt.clear_exception();
                ok = false;
                break;
            }
        }
    }
    if ok {
        *out = results;
    }
    black_box(&results);
    Some(ok)
}

/// [`limbs`] with the negative operands' two's complement copies.
#[cold]
#[expect(clippy::too_many_arguments, reason = "the state `run` gathered")]
fn with_negatives(
    rt: &mut Rt,
    compiled: &Compiled,
    output: Output,
    (kernel, lanes): (Option<Kernel>, &mut Lanes),
    donors: &[Value; MAX_OUTPUTS],
    results: &mut [Value; MAX_OUTPUTS],
    n: usize,
    mut ptr: [*const u64; MAX_INPUTS],
    len: &[usize; MAX_INPUTS],
    (copy, negative): (u32, u32),
) -> Option<u8> {
    // Copies on the stack while they fit, else on the heap; each stays put once made.
    const STACK: usize = 256;
    let mut stack = [core::mem::MaybeUninit::<u64>::uninit(); STACK];
    let mut used = 0;
    let mut copies: Vec<Vec<u64>> = Vec::new();
    for k in 0..compiled.shape.inputs() {
        if copy & (1 << k) != 0 {
            // SAFETY: `ptr[k]` holds `len[k]` limbs of a rooted operand.
            let magnitude = unsafe { core::slice::from_raw_parts(ptr[k], len[k]) };
            if used + magnitude.len() <= STACK {
                let mut carry = true;
                for (slot, &w) in stack[used..].iter_mut().zip(magnitude) {
                    let (v, c) = (!w).overflowing_add(u64::from(carry));
                    slot.write(v);
                    carry = c;
                }
                ptr[k] = stack[used].as_ptr();
                used += magnitude.len();
            } else {
                let mut copy = Vec::new();
                negate_into(magnitude, &mut copy);
                ptr[k] = copy.as_ptr();
                copies.push(copy);
            }
        }
    }
    limbs(rt, compiled, output, (kernel, lanes), donors, results, n, &ptr, len, negative)
}

/// The limb loop over `n` limbs and the results it leaves.
#[expect(clippy::too_many_arguments, reason = "the state `run` gathered")]
fn limbs(
    rt: &mut Rt,
    compiled: &Compiled,
    output: Output,
    (kernel, lanes): (Option<Kernel>, &mut Lanes),
    donors: &[Value; MAX_OUTPUTS],
    results: &mut [Value; MAX_OUTPUTS],
    n: usize,
    ptr: &[*const u64; MAX_INPUTS],
    len: &[usize; MAX_INPUTS],
    negative: u32,
) -> Option<u8> {
    let shape = &compiled.shape;
    let inputs = shape.inputs();
    // Destinations: a donor's slot, a fresh magnitude, or (for at most two limbs) the stack.
    let outputs = shape.outputs.len();
    let mut stack_out = [[0_u64; 2]; MAX_OUTPUTS];
    let mut dest = [core::ptr::null_mut::<u64>(); MAX_OUTPUTS];
    let mut object: [Option<Gc<BigInt>>; MAX_OUTPUTS] = [None; MAX_OUTPUTS];
    for o in 0..outputs {
        if n < 3 {
            dest[o] = stack_out[o].as_mut_ptr();
            continue;
        }
        let object_of = |v: Value| if compiled.js { js_object(v) } else { Gc::<BigInt>::exact(v) };
        if let Some(donor) = object_of(donors[o])
            && !object[..o].contains(&Some(donor))
            // SAFETY: the caller owns each donor exclusively.
            && let Some((_, _, slot)) = unsafe { BigInt::owned_magnitude_meta(donor) }
            && slot >= n
        {
            object[o] = Some(donor);
            results[o] = donors[o];
            // SAFETY: exclusive ownership and `n <= slot`; inputs are only read through raw
            // pointers below.
            dest[o] = unsafe { BigInt::owned_words_mut(donor, n) }.as_mut_ptr();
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
            return None;
        };
        dest[o] = words.as_mut_ptr();
        results[o] = value;
        object[o] = object_of(value);
    }
    // The heap moves nothing, so every pointer above stays valid through the allocations:
    // the operands, donors and fresh results are rooted.

    for &(at, carry) in &compiled.stateful {
        lanes.carry[usize::from(at)] = carry;
        lanes.prev[usize::from(at)] = 0;
    }
    let mut j = 0;
    while j < n {
        let mut end = n;
        for k in 0..inputs {
            if j < len[k] {
                end = end.min(len[k]);
                // SAFETY: `j < len`.
                lanes.inputs[k] = unsafe { ptr[k].add(j) };
            } else {
                end = end.min(j + PAD);
                lanes.inputs[k] = if negative & (1 << k) != 0 { ONES.as_ptr() } else { ZEROS.as_ptr() };
            }
        }
        for o in 0..outputs {
            // SAFETY: every destination holds `n` limbs.
            lanes.outputs[o] = unsafe { dest[o].add(j) };
        }
        match kernel {
            // SAFETY: the kernel was generated for `shape`; `end - j` limbs are readable at
            // every input and writable at every output.
            Some(kernel) => unsafe { kernel(lanes, end - j) },
            // SAFETY: as for the kernel.
            None => unsafe { portable(shape, lanes, end - j) },
        }
        j = end;
    }

    // Results: sign from the top limb, magnitudes in place, small values canonical.
    let mut pending = 0_u32;
    let mut owned = 0_u8;
    for o in 0..outputs {
        // SAFETY: `dest[o]` holds `n` initialized limbs no reference aliases.
        let words = unsafe { core::slice::from_raw_parts_mut(dest[o], n) };
        let negative = words[n - 1] >> 63 != 0;
        if negative {
            // Two's complement back to the magnitude.
            let mut carry = true;
            for w in words.iter_mut() {
                let (v, c) = (!*w).overflowing_add(u64::from(carry));
                *w = v;
                carry = c;
            }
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
                    return None;
                }
            }
        }
    }
    Some(owned)
}

/// The operations one by one through the interpreter's kernels: for operands or results the
/// limb loop does not take (arbitrary-precision ints).
fn generic(
    rt: &mut Rt,
    shape: &Shape,
    args: &[Value],
    results: &mut [Value; MAX_OUTPUTS],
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
        for (o, &node) in shape.outputs.iter().enumerate() {
            results[o] = nodes[usize::from(node)];
        }
    }
    black_box(&nodes);
    ok
}

/// The portable executor (any target): [`Kernel`]'s contract, a block of limbs at a time.
///
/// # Safety
/// As for a [`Kernel`] generated for `shape`.
pub unsafe fn portable(shape: &Shape, lanes: &mut Lanes, count: usize) {
    const BLOCK: usize = 32;
    let mut block = [[0_u64; BLOCK]; MAX_NODES];
    let mut input = [[0_u64; BLOCK]; MAX_INPUTS];
    let inputs = shape.inputs();
    let mut done = 0;
    while done < count {
        let len = (count - done).min(BLOCK);
        // Every input is read before any output is written (an output may be an input's slot).
        for k in 0..inputs {
            for (i, w) in input[k][..len].iter_mut().enumerate() {
                // SAFETY: `count` limbs are readable at each input.
                *w = unsafe { lanes.inputs[k].add(done + i).read() };
            }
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
                    let mut carry = lanes.carry[at] != 0;
                    for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
                        let (s, c1) = x.overflowing_add(*y);
                        let (s, c2) = s.overflowing_add(u64::from(carry));
                        *d = s;
                        carry = c1 | c2;
                    }
                    lanes.carry[at] = u64::from(carry);
                }
                Op::Sub => {
                    let mut borrow = lanes.carry[at] == 0;
                    for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
                        let (s, b1) = x.overflowing_sub(*y);
                        let (s, b2) = s.overflowing_sub(u64::from(borrow));
                        *d = s;
                        borrow = b1 | b2;
                    }
                    lanes.carry[at] = u64::from(!borrow);
                }
                Op::Shl => {
                    let k = u32::from(node.shift);
                    let mut prev = lanes.prev[at];
                    for (d, x) in dst.iter_mut().zip(a) {
                        *d = x << k | prev >> (64 - k);
                        prev = *x;
                    }
                    lanes.prev[at] = prev;
                }
            }
        }
        for (o, &node) in shape.outputs.iter().enumerate() {
            for (i, w) in block[usize::from(node)][..len].iter().enumerate() {
                // SAFETY: `count` limbs are writable at each output.
                unsafe { lanes.outputs[o].add(done + i).write(*w) };
            }
        }
        done += len;
    }
}
