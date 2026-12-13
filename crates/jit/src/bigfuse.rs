//! Generated limb loops for fused big-int regions (`opt::bigfuse`, `objects::int::fused`).
//!
//! One kernel per distinct [`Shape`], shared by every trace (a process-wide cache of at most
//! [`MAX_KERNELS`]); a shape it cannot take (out of registers, another target) runs the
//! portable executor instead. `X2_JIT_NOFUSEDKERNEL` (any value but empty or `0`) turns the
//! generated kernels off; `X2_JIT_FUSEDSCALAR` keeps them on general registers only.

use std::sync::Mutex;

use objects::int::fused::{Kernel, Shape};

/// Kernels the cache keeps; further shapes run the portable executor.
const MAX_KERNELS: usize = 256;

static CACHE: Mutex<Vec<(Shape, Option<usize>)>> = Mutex::new(Vec::new());

fn knob(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

fn disabled() -> bool {
    static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| knob("X2_JIT_NOFUSEDKERNEL"));
    *OFF
}

/// The generated limb loop for `shape`, or `None` to run the portable executor.
pub(crate) fn kernel(shape: &Shape) -> Option<Kernel> {
    if disabled() {
        return None;
    }
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let address = if let Some((_, address)) = cache.iter().find(|(s, _)| s == shape) {
        *address
    } else {
        if cache.len() >= MAX_KERNELS {
            return None;
        }
        let address = generate(shape);
        cache.push((shape.clone(), address));
        address
    };
    // SAFETY: `generate` published a function with the `Kernel` ABI at this address.
    address.map(|a| unsafe { core::mem::transmute::<usize, Kernel>(a) })
}

#[cfg(target_arch = "aarch64")]
fn generate(shape: &Shape) -> Option<usize> {
    let words = arm64::kernel(shape, !knob("X2_JIT_FUSEDSCALAR"))?;
    publish(&words)
}

#[cfg(not(target_arch = "aarch64"))]
fn generate(_shape: &Shape) -> Option<usize> {
    None
}

/// Copies `words` into a fresh executable mapping that lives for the rest of the process.
#[cfg(target_arch = "aarch64")]
fn publish(words: &[u32]) -> Option<usize> {
    use pal::memory;
    let bytes = words.len() * 4;
    let len = bytes.checked_next_multiple_of(memory::page_size())?;
    let base = memory::allocate_code(len).ok()?;
    // SAFETY: the mapping is fresh, writable on this thread and `len >= bytes`; this thread
    // runs no generated code until `seal_code` makes it executable again.
    unsafe {
        core::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), base.as_ptr(), bytes);
        memory::seal_code(base, len, bytes).ok()?;
    }
    Some(base.as_ptr() as usize)
}

#[cfg(target_arch = "aarch64")]
pub(crate) mod arm64 {
    //! AArch64 kernels: two limbs per iteration, each node computed for both limbs in a row,
    //! intermediates in registers. `ADD`/`SUB` nodes (and the nodes feeding only them) run
    //! on general registers (`LDP`/`STP` with post-increment, `ADCS`/`SBCS`, a left shift as
    //! one `EXTR` per limb); every other node runs on NEON registers, both limbs in one
    //! instruction (a left shift: `EXT` of the previous pair, `USHR`, `SLI`). A value crosses
    //! once to the other register file where a node there reads it. One `ADD`/`SUB` keeps
    //! its carry in `NZCV` through the loop (nothing else in the loop sets flags); with
    //! several, each restores and saves its own around its `ADCS`/`SBCS`.

    use core::mem::offset_of;

    use objects::int::fused::{Lanes, Op, Shape, Src};

    /// The [`Lanes`] on entry, then the next segment's [`objects::int::fused::Event`].
    const LANES: u8 = 0;
    const COUNT: u8 = 1;
    /// Scratch for the prologue and epilogue, and the input a segment switches.
    const SCRATCH: u8 = 17;

    fn rrr(base: u32, d: u8, n: u8, m: u8) -> u32 {
        base | u32::from(m) << 16 | u32::from(n) << 5 | u32::from(d)
    }
    fn and(d: u8, n: u8, m: u8) -> u32 { rrr(0x8A00_0000, d, n, m) }
    fn orr(d: u8, n: u8, m: u8) -> u32 { rrr(0xAA00_0000, d, n, m) }
    fn eor(d: u8, n: u8, m: u8) -> u32 { rrr(0xCA00_0000, d, n, m) }
    fn adcs(d: u8, n: u8, m: u8) -> u32 { rrr(0xBA00_0000, d, n, m) }
    fn sbcs(d: u8, n: u8, m: u8) -> u32 { rrr(0xFA00_0000, d, n, m) }
    /// `(n:m) >> lsb`.
    fn extr(d: u8, n: u8, m: u8, lsb: u32) -> u32 { rrr(0x93C0_0000, d, n, m) | lsb << 10 }
    fn mov(d: u8, m: u8) -> u32 { orr(d, 31, m) }
    fn ldr_post(t: u8, n: u8) -> u32 { rrr(0xF840_0400 | 8 << 12, t, n, 0) }
    fn str_post(t: u8, n: u8) -> u32 { rrr(0xF800_0400 | 8 << 12, t, n, 0) }
    fn ldp_post(t: u8, t2: u8, n: u8) -> u32 { rrr(0xA8C0_0000 | 2 << 15, t, n, 0) | u32::from(t2) << 10 }
    fn stp_post(t: u8, t2: u8, n: u8) -> u32 { rrr(0xA880_0000 | 2 << 15, t, n, 0) | u32::from(t2) << 10 }
    /// `stp t, t2, [sp, #-16]!`
    fn push(t: u8, t2: u8) -> u32 { rrr(0xA980_0000 | 0x7e << 15, t, 31, 0) | u32::from(t2) << 10 }
    /// `ldp t, t2, [sp], #16`
    fn pop(t: u8, t2: u8) -> u32 { ldp_post(t, t2, 31) }
    /// `stp dt, dt2, [sp, #-16]!`
    fn push_d(t: u8, t2: u8) -> u32 { rrr(0x6D80_0000 | 0x7e << 15, t, 31, 0) | u32::from(t2) << 10 }
    /// `ldp dt, dt2, [sp], #16`
    fn pop_d(t: u8, t2: u8) -> u32 { rrr(0x6CC0_0000 | 2 << 15, t, 31, 0) | u32::from(t2) << 10 }
    fn ldr_off(t: u8, n: u8, offset: usize) -> u32 { rrr(0xF940_0000 | ((offset / 8) as u32) << 10, t, n, 0) }
    /// `cmp n, #1`: C = (n != 0) for a carry of 0 or 1.
    fn cmp1(n: u8) -> u32 { 0xF100_041F | u32::from(n) << 5 }
    /// `cset d, cs`
    fn cset_cs(d: u8) -> u32 { 0x9A9F_37E0 | u32::from(d) }
    fn sub1(d: u8) -> u32 { rrr(0xD100_0400, d, d, 0) }
    fn lsr1(d: u8) -> u32 { rrr(0xD340_FC00 | 1 << 16, d, d, 0) }
    const RET: u32 = 0xD65F_03C0;
    fn cbnz(t: u8, words: i32) -> u32 { 0xB500_0000 | ((words as u32) & 0x7ffff) << 5 | u32::from(t) }
    fn cbz(t: u8, words: i32) -> u32 { 0xB400_0000 | ((words as u32) & 0x7ffff) << 5 | u32::from(t) }
    /// `tbz t, #0`
    fn tbz0(t: u8, words: i32) -> u32 { 0x3600_0000 | ((words as u32) & 0x3fff) << 5 | u32::from(t) }
    /// `tbnz t, #7`
    fn tbnz7(t: u8, words: i32) -> u32 { 0x3738_0000 | ((words as u32) & 0x3fff) << 5 | u32::from(t) }
    fn b(words: i32) -> u32 { 0x1400_0000 | (words as u32) & 0x03ff_ffff }
    fn br(n: u8) -> u32 { 0xD61F_0000 | u32::from(n) << 5 }
    /// `adr d, #bytes`
    fn adr(d: u8, bytes: u32) -> u32 { 0x1000_0000 | (bytes & 3) << 29 | (bytes >> 2 & 0x7ffff) << 5 | u32::from(d) }
    /// `add d, n, m, lsl #3`
    fn add_lsl3(d: u8, n: u8, m: u8) -> u32 { rrr(0x8B00_0000 | 3 << 10, d, n, m) }
    /// `add d, n, #imm` (`imm < 4096`).
    fn add_imm(d: u8, n: u8, imm: usize) -> u32 { rrr(0x9100_0000 | (imm as u32) << 10, d, n, 0) }
    /// `movz d, #imm`
    fn movz(d: u8, imm: u16) -> u32 { 0xD280_0000 | u32::from(imm) << 5 | u32::from(d) }
    /// `ldp t, t2, [n], #24`: one [`objects::int::fused::Event`]'s first two words.
    fn ldp_post24(t: u8, t2: u8, n: u8) -> u32 { rrr(0xA8C0_0000 | 3 << 15, t, n, 0) | u32::from(t2) << 10 }
    /// `ldur t, [n, #-8]`
    fn ldur_back(t: u8, n: u8) -> u32 { rrr(0xF840_0000 | 0x1f8 << 12, t, n, 0) }

    // NEON: `q` selects both 64-bit lanes (else the low one).
    fn q(base: u32, wide: bool) -> u32 { base | u32::from(wide) << 30 }
    fn vand(wide: bool, d: u8, n: u8, m: u8) -> u32 { rrr(q(0x0E20_1C00, wide), d, n, m) }
    fn vorr(wide: bool, d: u8, n: u8, m: u8) -> u32 { rrr(q(0x0EA0_1C00, wide), d, n, m) }
    fn veor(wide: bool, d: u8, n: u8, m: u8) -> u32 { rrr(q(0x2E20_1C00, wide), d, n, m) }
    /// `ext d.16b, n.16b, m.16b, #8`: `[n.d[1], m.d[0]]`.
    fn ext8(d: u8, n: u8, m: u8) -> u32 { rrr(0x6E00_4000, d, n, m) }
    /// `ushr d.2d, n.2d, #s` (`1 <= s <= 63`).
    fn ushr(d: u8, n: u8, s: u32) -> u32 { rrr(0x6F00_0400 | (128 - s) << 16, d, n, 0) }
    /// `sli d.2d, n.2d, #s`.
    fn sli(d: u8, n: u8, s: u32) -> u32 { rrr(0x6F00_5400 | (64 + s) << 16, d, n, 0) }
    /// `mov d.d[1], n.d[0]`.
    fn ins_lane1(d: u8, n: u8) -> u32 { rrr(0x6E18_0400, d, n, 0) }
    /// `mov d.d[1], xn`.
    fn ins_gpr1(d: u8, n: u8) -> u32 { rrr(0x4E18_1C00, d, n, 0) }
    /// `fmov dd, xn` (clears the upper lane).
    fn fmov_to_v(d: u8, n: u8) -> u32 { rrr(0x9E67_0000, d, n, 0) }
    /// `fmov xd, dn`.
    fn fmov_to_x(d: u8, n: u8) -> u32 { rrr(0x9E66_0000, d, n, 0) }
    /// `mov xd, vn.d[1]`.
    fn umov1(d: u8, n: u8) -> u32 { rrr(0x4E18_3C00, d, n, 0) }
    /// Post-increment load / store of a `q` (16 bytes) or `d` (8 bytes) register.
    fn vldr_post(wide: bool, t: u8, n: u8) -> u32 {
        if wide { rrr(0x3CC1_0400, t, n, 0) } else { rrr(0xFC40_8400, t, n, 0) }
    }
    fn vstr_post(wide: bool, t: u8, n: u8) -> u32 {
        if wide { rrr(0x3C81_0400, t, n, 0) } else { rrr(0xFC00_8400, t, n, 0) }
    }
    /// `ldur q/d t, [n, #-16/-8]`: the limbs a post-increment load just passed.
    fn vldur_back(wide: bool, t: u8, n: u8) -> u32 {
        if wide { rrr(0x3CDF_0000, t, n, 0) } else { rrr(0xFC5F_8000, t, n, 0) }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Dom {
        /// General registers.
        S,
        /// NEON registers.
        V,
    }

    /// Where each node runs: `ADD`/`SUB` and the nodes only they read on general registers,
    /// the others on NEON (unless `vector` is off).
    fn domains(shape: &Shape, vector: bool) -> Vec<Dom> {
        let n = shape.nodes.len();
        let mut users = vec![Vec::new(); n];
        for (at, node) in shape.nodes.iter().enumerate() {
            for src in [node.a, node.b] {
                if let Src::Node(p) = src {
                    users[usize::from(p)].push(at);
                }
            }
        }
        let mut dom = vec![Dom::S; n];
        if !vector {
            return dom;
        }
        for at in (0..n).rev() {
            let op = shape.nodes[at].op;
            dom[at] = if matches!(op, Op::Add | Op::Sub)
                || (!users[at].is_empty() && users[at].iter().all(|&u| dom[u] == Dom::S))
            {
                Dom::S
            } else {
                Dom::V
            };
        }
        dom
    }

    /// The registers a kernel pins for the whole loop.
    struct Fixed {
        inputs: Vec<u8>,
        outputs: Vec<u8>,
        /// Per `Shl` node: the previous operand limb (general) or pair (NEON, lane 1).
        prev: Vec<Option<u8>>,
        carry: Vec<Option<u8>>,
        /// The node whose carry lives in the flags.
        flag_carry: Option<usize>,
        gpool: Vec<u8>,
        vpool: Vec<u8>,
    }

    fn fixed(shape: &Shape, dom: &[Dom]) -> Option<Fixed> {
        let mut free: Vec<u8> = (2..=16).chain(19..=30).collect();
        let mut vfree: Vec<u8> = (0..=7).chain(16..=31).chain(8..=15).collect();
        let take = |pool: &mut Vec<u8>| if pool.is_empty() { None } else { Some(pool.remove(0)) };
        let inputs = (0..shape.inputs()).map(|_| take(&mut free)).collect::<Option<Vec<_>>>()?;
        let outputs = shape.outputs.iter().map(|_| take(&mut free)).collect::<Option<Vec<_>>>()?;
        let mut prev = vec![None; shape.nodes.len()];
        for (at, node) in shape.nodes.iter().enumerate() {
            if node.op == Op::Shl {
                prev[at] = Some(if dom[at] == Dom::S { take(&mut free)? } else { take(&mut vfree)? });
            }
        }
        let carriers: Vec<usize> =
            (0..shape.nodes.len()).filter(|&n| matches!(shape.nodes[n].op, Op::Add | Op::Sub)).collect();
        let flag_carry = (carriers.len() == 1).then(|| carriers[0]);
        let mut carry = vec![None; shape.nodes.len()];
        if carriers.len() > 1 {
            for &n in &carriers {
                carry[n] = Some(take(&mut free)?);
            }
        }
        // `pop` takes from the end: caller-saved registers first.
        free.reverse();
        vfree.reverse();
        Some(Fixed { inputs, outputs, prev, carry, flag_carry, gpool: free, vpool: vfree })
    }

    #[derive(Clone, Copy)]
    enum Step {
        Load(usize),
        Node(usize),
        Store(usize),
    }

    /// Value index: inputs first, then nodes.
    fn value(shape: &Shape, src: Src) -> usize {
        match src {
            Src::Input(k) => usize::from(k),
            Src::Node(n) => shape.inputs() + usize::from(n),
        }
    }

    fn operands(node: objects::int::fused::Node) -> impl Iterator<Item = Src> {
        [Some(node.a), (node.op != Op::Shl).then_some(node.b)].into_iter().flatten()
    }

    /// The order of one step: each input loaded before its first use, every load before
    /// any store, each output stored as early as that allows.
    fn schedule(shape: &Shape) -> Vec<Step> {
        let inputs = shape.inputs();
        let mut used = vec![false; inputs];
        for node in &shape.nodes {
            for src in operands(*node) {
                if let Src::Input(k) = src {
                    used[usize::from(k)] = true;
                }
            }
        }
        let mut remaining = used.iter().filter(|&&u| u).count();
        let mut loaded = vec![false; inputs];
        let mut steps = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        for (n, node) in shape.nodes.iter().enumerate() {
            for src in operands(*node) {
                if let Src::Input(k) = src
                    && !loaded[usize::from(k)]
                {
                    loaded[usize::from(k)] = true;
                    remaining -= 1;
                    steps.push(Step::Load(usize::from(k)));
                }
            }
            steps.push(Step::Node(n));
            pending.extend(shape.outputs.iter().enumerate().filter(|&(_, &o)| usize::from(o) == n).map(|(i, _)| i));
            if remaining == 0 {
                steps.extend(pending.drain(..).map(Step::Store));
            }
        }
        steps.extend(pending.drain(..).map(Step::Store));
        steps
    }

    /// Registers of one value in one register file (`[lo, hi]` general, `[v, _]` NEON).
    type Regs = Option<[u8; 2]>;

    struct Body<'a> {
        shape: &'a Shape,
        fixed: &'a Fixed,
        dom: &'a [Dom],
        lanes: usize,
        code: Vec<u32>,
        gfree: Vec<u8>,
        vfree: Vec<u8>,
        regs: Vec<[Regs; 2]>,
        last: Vec<[usize; 2]>,
        touched: u64,
    }

    impl Body<'_> {
        fn file(d: Dom) -> usize {
            match d {
                Dom::S => 0,
                Dom::V => 1,
            }
        }

        fn alloc(&mut self, d: Dom) -> Option<[u8; 2]> {
            let mut r = [0; 2];
            match d {
                Dom::S => {
                    for slot in r.iter_mut().take(self.lanes) {
                        *slot = self.gfree.pop()?;
                        self.touched |= 1 << *slot;
                    }
                }
                Dom::V => {
                    r[0] = self.vfree.pop()?;
                    self.touched |= 1 << (32 + r[0]);
                }
            }
            Some(r)
        }

        fn release(&mut self, d: Dom, r: [u8; 2]) {
            match d {
                Dom::S => self.gfree.extend(r.iter().take(self.lanes).rev()),
                Dom::V => self.vfree.push(r[0]),
            }
        }

        /// Frees value `v`'s registers in `d` when step `i` was its last reader there.
        fn retire(&mut self, v: usize, d: Dom, i: usize) {
            let f = Self::file(d);
            if self.last[v][f] == i
                && let Some(r) = self.regs[v][f].take()
            {
                self.release(d, r);
            }
        }

        /// Value `v` in register file `d`, crossing over from the other one if needed.
        fn get(&mut self, v: usize, d: Dom) -> Option<[u8; 2]> {
            if let Some(r) = self.regs[v][Self::file(d)] {
                return Some(r);
            }
            let wide = self.lanes == 2;
            let r = self.alloc(d)?;
            match d {
                Dom::V => {
                    let g = self.regs[v][0]?;
                    self.code.push(fmov_to_v(r[0], g[0]));
                    if wide {
                        self.code.push(ins_gpr1(r[0], g[1]));
                    }
                }
                Dom::S => {
                    let x = self.regs[v][1]?[0];
                    self.code.push(fmov_to_x(r[0], x));
                    if wide {
                        self.code.push(umov1(r[1], x));
                    }
                }
            }
            self.regs[v][Self::file(d)] = Some(r);
            Some(r)
        }

        fn step(&mut self, i: usize, step: Step) -> Option<()> {
            let shape = self.shape;
            let wide = self.lanes == 2;
            match step {
                Step::Load(k) => {
                    let p = self.fixed.inputs[k];
                    let (in_s, in_v) = (self.last[k][0] != usize::MAX, self.last[k][1] != usize::MAX);
                    if in_s {
                        let r = self.alloc(Dom::S)?;
                        self.code.push(if wide { ldp_post(r[0], r[1], p) } else { ldr_post(r[0], p) });
                        self.regs[k][0] = Some(r);
                    }
                    if in_v {
                        let r = self.alloc(Dom::V)?;
                        self.code.push(if in_s { vldur_back(wide, r[0], p) } else { vldr_post(wide, r[0], p) });
                        self.regs[k][1] = Some(r);
                    }
                }
                Step::Store(o) => {
                    let n = usize::from(shape.outputs[o]);
                    let v = shape.inputs() + n;
                    let d = self.dom[n];
                    let r = self.regs[v][Self::file(d)]?;
                    let q = self.fixed.outputs[o];
                    self.code.push(match (d, wide) {
                        (Dom::S, true) => stp_post(r[0], r[1], q),
                        (Dom::S, false) => str_post(r[0], q),
                        (Dom::V, _) => vstr_post(wide, r[0], q),
                    });
                    self.retire(v, d, i);
                }
                Step::Node(n) => {
                    let node = shape.nodes[n];
                    let d = self.dom[n];
                    let (va, vb) = (value(shape, node.a), value(shape, node.b));
                    let a = self.get(va, d)?;
                    let b = if node.op == Op::Shl { a } else { self.get(vb, d)? };
                    let f = Self::file(d);
                    let out = if node.op == Op::Shl {
                        let t = self.alloc(d)?;
                        let prev = self.fixed.prev[n]?;
                        let k = u32::from(node.shift);
                        match d {
                            Dom::S => {
                                self.code.push(extr(t[0], a[0], prev, 64 - k));
                                if wide {
                                    self.code.push(extr(t[1], a[1], a[0], 64 - k));
                                }
                                self.code.push(mov(prev, a[self.lanes - 1]));
                            }
                            Dom::V => {
                                self.code.push(ext8(t[0], prev, a[0]));
                                self.code.push(ushr(t[0], t[0], 64 - k));
                                self.code.push(sli(t[0], a[0], k));
                                self.code.push(if wide { vorr(true, prev, a[0], a[0]) } else { ins_lane1(prev, a[0]) });
                            }
                        }
                        self.retire(va, d, i);
                        t
                    } else {
                        let dies_a = self.last[va][f] == i;
                        let dies_b = self.last[vb][f] == i && vb != va;
                        let t = if dies_a {
                            self.regs[va][f].take()?
                        } else if dies_b {
                            self.regs[vb][f].take()?
                        } else {
                            self.alloc(d)?
                        };
                        let carry = self.fixed.carry[n];
                        if let Some(c) = carry {
                            self.code.push(cmp1(c));
                        }
                        match d {
                            Dom::S => {
                                for l in 0..self.lanes {
                                    self.code.push(match node.op {
                                        Op::And => and(t[l], a[l], b[l]),
                                        Op::Or => orr(t[l], a[l], b[l]),
                                        Op::Xor => eor(t[l], a[l], b[l]),
                                        Op::Add => adcs(t[l], a[l], b[l]),
                                        Op::Sub => sbcs(t[l], a[l], b[l]),
                                        Op::Shl => unreachable!(),
                                    });
                                }
                            }
                            Dom::V => self.code.push(match node.op {
                                Op::And => vand(wide, t[0], a[0], b[0]),
                                Op::Or => vorr(wide, t[0], a[0], b[0]),
                                Op::Xor => veor(wide, t[0], a[0], b[0]),
                                _ => return None,
                            }),
                        }
                        if let Some(c) = carry {
                            self.code.push(cset_cs(c));
                        }
                        // The other operand's registers, unless `t` took them.
                        if dies_a && dies_b {
                            self.retire(vb, d, i);
                        }
                        t
                    };
                    self.regs[shape.inputs() + n][f] = Some(out);
                }
            }
            Some(())
        }
    }

    /// One step of `lanes` (1 or 2) limbs; `None` when the registers run out.
    fn body(shape: &Shape, fixed: &Fixed, dom: &[Dom], steps: &[Step], lanes: usize) -> Option<(Vec<u32>, u64)> {
        let nvalues = shape.inputs() + shape.nodes.len();
        // The last step reading each value in each register file (`usize::MAX`: none).
        let mut last = vec![[usize::MAX; 2]; nvalues];
        for (i, step) in steps.iter().enumerate() {
            match *step {
                Step::Node(n) => {
                    let f = Body::file(dom[n]);
                    for src in operands(shape.nodes[n]) {
                        last[value(shape, src)][f] = i;
                    }
                }
                Step::Store(o) => {
                    let n = usize::from(shape.outputs[o]);
                    last[shape.inputs() + n][Body::file(dom[n])] = i;
                }
                Step::Load(_) => {}
            }
        }
        let mut b = Body {
            shape,
            fixed,
            dom,
            lanes,
            code: Vec::new(),
            gfree: fixed.gpool.clone(),
            vfree: fixed.vpool.clone(),
            regs: vec![[None; 2]; nvalues],
            last,
            touched: 0,
        };
        for (i, &step) in steps.iter().enumerate() {
            b.step(i, step)?;
        }
        Some((b.code, b.touched))
    }

    /// The kernel's instruction words (`vector`: NEON for the nodes that allow it), or
    /// `None` when the shape needs more registers.
    pub(crate) fn kernel(shape: &Shape, vector: bool) -> Option<Vec<u32>> {
        if !shape.valid() {
            return None;
        }
        let dom = domains(shape, vector);
        let fixed = fixed(shape, &dom)?;
        let steps = schedule(shape);
        let (single, mut touched) = body(shape, &fixed, &dom, &steps, 1)?;
        let double = body(shape, &fixed, &dom, &steps, 2);
        if let Some((_, t)) = &double {
            touched |= t;
        }
        for &r in fixed.inputs.iter().chain(&fixed.outputs).chain(fixed.carry.iter().flatten()) {
            touched |= 1 << r;
        }
        for (at, r) in fixed.prev.iter().enumerate() {
            if let Some(r) = r {
                touched |= 1 << (u32::from(*r) + if dom[at] == Dom::V { 32 } else { 0 });
            }
        }
        // Callee-saved registers in use (x19..x30, d8..d15), saved in pairs.
        let mut saved: Vec<u8> = (19..=30).filter(|&r| touched & (1 << r) != 0).collect();
        if saved.len() % 2 == 1 {
            saved.push(SCRATCH);
        }
        let mut vsaved: Vec<u8> = (8..=15).filter(|&r| touched & (1 << (32 + r)) != 0).collect();
        if vsaved.len() % 2 == 1 {
            vsaved.push(if vsaved.contains(&8) { 9 } else { 8 });
            vsaved.sort_unstable();
            vsaved.dedup();
            if vsaved.len() % 2 == 1 {
                vsaved.push(15);
            }
        }

        let in_off = offset_of!(Lanes, inputs);
        let out_off = offset_of!(Lanes, outputs);
        let mut code = Vec::new();
        for pair in saved.chunks(2) {
            code.push(push(pair[0], pair[1]));
        }
        for pair in vsaved.chunks(2) {
            code.push(push_d(pair[0], pair[1]));
        }
        for (k, &r) in fixed.inputs.iter().enumerate() {
            code.push(ldr_off(r, LANES, in_off + 8 * k));
        }
        for (o, &r) in fixed.outputs.iter().enumerate() {
            code.push(ldr_off(r, LANES, out_off + 8 * o));
        }
        // Fresh state: no previous limb, carry 0 (`+`) or no borrow (`-`, C set).
        for (n, r) in fixed.prev.iter().enumerate() {
            if let Some(r) = *r {
                code.push(if dom[n] == Dom::S { mov(r, 31) } else { fmov_to_v(r, 31) });
            }
        }
        let init = |n: usize| u16::from(shape.nodes[n].op == Op::Sub);
        for (n, r) in fixed.carry.iter().enumerate() {
            if let Some(r) = r {
                code.push(movz(*r, init(n)));
            }
        }
        if let Some(n) = fixed.flag_carry {
            code.push(movz(SCRATCH, init(n)));
            code.push(cmp1(SCRATCH));
        }
        code.push(add_imm(LANES, LANES, offset_of!(Lanes, events)));
        // Each segment: its limbs, then the input it switches (nothing in between sets flags).
        let next = code.len();
        code.push(ldp_post24(COUNT, SCRATCH, LANES));
        let mut after_fixups = Vec::new();
        let body = if let Some((double, _)) = &double {
            // An odd count starts with one limb.
            code.push(tbz0(COUNT, 1 + single.len() as i32));
            code.extend_from_slice(&single);
            code.push(lsr1(COUNT));
            double
        } else {
            &single
        };
        after_fixups.push(code.len());
        code.push(0);
        let top = code.len();
        code.extend_from_slice(body);
        code.push(sub1(COUNT));
        code.push(cbnz(COUNT, top as i32 - code.len() as i32));
        let after = code.len();
        for at in after_fixups {
            code[at] = cbz(COUNT, after as i32 - at as i32);
        }
        // `END` (bit 7 set) leaves; input `k` jumps to its stub: `ldur`, `b next`.
        let done_fixup = code.len();
        code.push(0);
        code.push(adr(COUNT, 12));
        code.push(add_lsl3(COUNT, COUNT, SCRATCH));
        code.push(br(COUNT));
        for &r in &fixed.inputs {
            code.push(ldur_back(r, LANES));
            code.push(b(next as i32 - code.len() as i32));
        }
        code[done_fixup] = tbnz7(SCRATCH, code.len() as i32 - done_fixup as i32);
        for pair in vsaved.chunks(2).rev() {
            code.push(pop_d(pair[0], pair[1]));
        }
        for pair in saved.chunks(2).rev() {
            code.push(pop(pair[0], pair[1]));
        }
        code.push(RET);
        Some(code)
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use objects::int::fused::{END, Event, Lanes, MAX_INPUTS, MAX_NODES, MAX_OUTPUTS, Node, Op, Shape, Src, portable};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn shape(rng: &mut Rng) -> Shape {
        let values = 1 + rng.below(6) as u8;
        let consts: Vec<i64> = (0..rng.below(3)).map(|_| rng.next() as i64 >> rng.below(64)).collect();
        let inputs = usize::from(values) + consts.len();
        let count = 1 + rng.below(MAX_NODES);
        let mut nodes = Vec::new();
        for at in 0..count {
            let src = |rng: &mut Rng| {
                if at > 0 && rng.below(3) != 0 {
                    Src::Node(rng.below(at) as u8)
                } else {
                    Src::Input(rng.below(inputs) as u8)
                }
            };
            let op = [Op::And, Op::Or, Op::Xor, Op::Add, Op::Sub, Op::Shl][rng.below(6)];
            let a = src(rng);
            let b = if op == Op::Shl { a } else { src(rng) };
            nodes.push(Node { op, a, b, shift: 1 + rng.below(63) as u8 });
        }
        let mut outputs = vec![(count - 1) as u8];
        for _ in 0..rng.below(MAX_OUTPUTS) {
            let o = rng.below(count) as u8;
            if !outputs.contains(&o) {
                outputs.push(o);
            }
        }
        Shape { values, consts, nodes, outputs }
    }

    /// Generated kernels (general registers only, and with NEON) against the portable
    /// executor, over random shapes and segments (inputs of any length switching to their
    /// padding, segments without limbs), including outputs that overwrite their own inputs.
    #[test]
    fn kernels_match_the_portable_executor() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut checked = 0;
        for round in 0..3000 {
            let shape = shape(&mut rng);
            let inputs = shape.inputs();
            for vector in [false, true] {
                let Some(words) = super::arm64::kernel(&shape, vector) else { continue };
                let address = super::publish(&words).expect("code");
                // SAFETY: a kernel for `shape` was just published there.
                let kernel = unsafe { core::mem::transmute::<usize, objects::int::fused::Kernel>(address) };
                let count = rng.below(38);
                let limb = |rng: &mut Rng| rng.next() >> rng.below(2) * rng.below(64);
                let data: Vec<Vec<u64>> = (0..MAX_INPUTS).map(|_| (0..count).map(|_| limb(&mut rng)).collect()).collect();
                let pads: Vec<Vec<u64>> = (0..MAX_INPUTS).map(|_| (0..count).map(|_| limb(&mut rng)).collect()).collect();
                // Input `k` switches to its padding after `len[k]` limbs (`count`: never).
                let len: Vec<usize> =
                    (0..inputs).map(|_| if rng.below(2) == 0 { count } else { rng.below(count + 1) }).collect();
                let mut order: Vec<usize> = (0..inputs).filter(|&k| len[k] < count).collect();
                order.sort_by_key(|&k| len[k]);
                let aliased = round % 3 == 0;
                let run = |native: bool| {
                    let mut ins = data.clone();
                    let mut outs = vec![vec![0_u64; count]; MAX_OUTPUTS];
                    let end = Event { limbs: 0, input: END, pad: core::ptr::null() };
                    let mut lanes = Lanes {
                        inputs: [core::ptr::null(); MAX_INPUTS],
                        outputs: [core::ptr::null_mut(); MAX_OUTPUTS],
                        events: [end; MAX_INPUTS + 1],
                    };
                    for (k, v) in ins.iter().enumerate() {
                        lanes.inputs[k] = v.as_ptr();
                    }
                    for (o, v) in outs.iter_mut().enumerate() {
                        lanes.outputs[o] = v.as_mut_ptr();
                    }
                    if aliased {
                        // Output 0 overwrites input 0 in place.
                        lanes.outputs[0] = ins[0].as_mut_ptr();
                    }
                    let mut done = 0;
                    for (s, &k) in order.iter().enumerate() {
                        // The padding continues where the input's own limbs end.
                        let pad = pads[k][len[k]..].as_ptr();
                        lanes.events[s] = Event { limbs: (len[k] - done) as u64, input: k as u64, pad };
                        done = len[k];
                    }
                    lanes.events[order.len()] = Event { limbs: (count - done) as u64, input: END, pad: core::ptr::null() };
                    // SAFETY: every input reads `count` limbs (its own, then its padding's) and
                    // every output writes as many.
                    unsafe {
                        if native { kernel(&lanes) } else { portable(&shape, &lanes) }
                    }
                    if aliased {
                        outs[0] = ins[0].clone();
                    }
                    outs
                };
                let want = run(false);
                let got = run(true);
                for o in 0..shape.outputs.len() {
                    assert_eq!(got[o], want[o], "output {o} of {shape:?} (vector {vector}, {count} limbs, lengths {len:?})");
                }
                checked += 1;
            }
        }
        assert!(checked > 2000, "{checked} kernels checked");
    }
}
