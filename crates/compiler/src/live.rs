//! Register liveness and the live-top table (codegen.md §1.3).
//!
//! The collector scans a frame only below the live top of its current instruction, so a
//! temporary that no later instruction reads stops keeping its object alive. Fixed slots
//! (`0 .. nlocals`) are implicit roots unless [`js_local_sets`] supplies a finer mask.
//! Both fixed and temporary masks are computed by
//! a backward may-analysis over the encoded code, its exception table and the implicit
//! edges of delegation loops. The verifier checks the table with a forward analysis over the
//! same [`Graph`].
//!
//! [`live_sets`] exposes the same fixed point per instruction (the recorder
//! and a future JIT size snapshots by it). Everything here reads code through [`LiveCode`],
//! so the runtime's loaded code objects are analysed exactly like compiler output.

use core::hint::cold_path;

use abi::{Access, Ins, Op, Role, Span};

use crate::code::{CellDesc, CodeUnit, Constant, ExceptionEntry, FunctionSpec, MAX_FRAMESIZE};
use crate::decode::{Instruction, decode, projected_call, projected_resume};
use crate::opflags::{ASSERT_NO_MESSAGE, RAISE_CAUSE, RAISE_EXC, YIELD_DELEGATED};

/// The parts of a code object that liveness reads.
///
/// Implemented by [`CodeUnit`]; the runtime implements it over a loaded code object's
/// canonical words and tables (a wrapper type in the crate that needs it).
pub trait LiveCode {
    /// The canonical instruction words.
    fn words(&self) -> &[Ins];
    /// Fixed slots: temporaries start here.
    fn nlocals(&self) -> u32;
    /// Frame slots the code touches.
    fn framesize(&self) -> u32;
    /// The exception table, sorted by `start`.
    fn exceptions(&self) -> &[ExceptionEntry];
    /// Loop-header PCs, ascending.
    fn loops(&self) -> &[u32];
    /// The `MAKE_FUNCTION` spec in constant `index`; `None` when that constant is not one.
    fn function_spec(&self, index: u32) -> Option<FunctionSpec>;
}

impl LiveCode for CodeUnit {
    fn words(&self) -> &[Ins] {
        &self.code
    }

    fn nlocals(&self) -> u32 {
        self.nlocals
    }

    fn framesize(&self) -> u32 {
        self.framesize
    }

    fn exceptions(&self) -> &[ExceptionEntry] {
        &self.exceptions
    }

    fn loops(&self) -> &[u32] {
        &self.loops
    }

    fn function_spec(&self, index: u32) -> Option<FunctionSpec> {
        match self.consts.get(index as usize) {
            Some(Constant::Function(spec)) => Some(spec.clone()),
            _ => None,
        }
    }
}

/// Up to four half-open register ranges.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ranges {
    items: [(u32, u32); 4],
    len: u8,
}

impl Ranges {
    const fn push(&mut self, start: u32, end: u32) {
        if start < end {
            self.items[self.len as usize] = (start, end);
            self.len += 1;
        }
    }

    const fn clear(&mut self) {
        self.len = 0;
    }

    /// The ranges, as `(first, end)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.items[..usize::from(self.len)].iter().copied()
    }

    fn end(&self) -> u32 {
        self.iter().map(|(_, end)| end).max().unwrap_or(0)
    }
}

/// The registers one instruction touches.
#[derive(Clone, Copy, Debug, Default)]
pub struct Effects {
    /// Registers whose values the instruction (or the vm on its behalf) reads.
    pub reads: Ranges,
    /// Registers it writes whenever it completes normally.
    pub writes: Ranges,
    /// A call's frame header `B-4 .. B`, which the vm fills when it pushes the callee.
    pub header: Option<(u32, u32)>,
}

impl Effects {
    /// One past the highest register the instruction touches.
    pub fn end(&self) -> u32 {
        self.reads
            .end()
            .max(self.writes.end())
            .max(self.header.map_or(0, |(_, end)| end))
    }

    const fn add(&mut self, access: Access, start: u32, end: u32) {
        if matches!(access, Access::Read | Access::ReadWrite) {
            self.reads.push(start, end);
        }
        if matches!(access, Access::Write | Access::ReadWrite) {
            self.writes.push(start, end);
        }
    }
}

/// The registers `ins` touches: its register operands by their roles in the opcode table,
/// plus the implicit ones codegen.md §1.3 lists.
///
/// `None` when a window underflows or overflows the register numbering or a
/// `MAKE_FUNCTION` spec constant is missing.
pub fn effects<C: LiveCode + ?Sized>(ins: &Instruction, code: &C) -> Option<Effects> {
    let mut effects = Effects::default();
    let count = u32::try_from(ins.count()).ok()?;
    for (index, field) in ins.fields.iter().enumerate() {
        let start = ins.value(index);
        match field.role {
            Role::Reg(access) => effects.add(access, start, start.checked_add(1)?),
            Role::Window(access, span) => {
                let len = match span {
                    Span::Fixed(len) => u32::from(len),
                    Span::Count => count,
                    Span::Pairs => count.checked_mul(2)?,
                    Span::UnpackEx => count.checked_add(1)?.checked_add(ins.value(3))?,
                    Span::Call | Span::CallMethod | Span::CallEx => {
                        let header = start.checked_sub(4)?;
                        let args = match span {
                            Span::Call => count,
                            Span::CallMethod => count.checked_add(1)?,
                            _ => 0,
                        };
                        effects.header = Some((header, start));
                        effects.reads.push(start - 2, start - 1);
                        effects.add(access, start, start.checked_add(args)?);
                        continue;
                    }
                };
                effects.add(access, start, start.checked_add(len)?);
            }
            _ => {}
        }
    }
    let a = ins.value(0);
    match ins.op {
        // Module in A+1, the imported value into A.
        Op::IMPORT_FROM => {
            effects.reads.clear();
            effects.writes.clear();
            effects.reads.push(a + 1, a + 2);
            effects.writes.push(a, a + 1);
        }
        // A and B are read only when the flags say they are present.
        Op::RAISE => {
            let flags = ins.value(2);
            effects.reads.clear();
            if flags & RAISE_EXC != 0 {
                effects.reads.push(a, a + 1);
            }
            if flags & RAISE_CAUSE != 0 {
                let b = ins.value(1);
                effects.reads.push(b, b + 1);
            }
        }
        Op::ASSERT_FAIL if ins.value(1) & ASSERT_NO_MESSAGE != 0 => effects.reads.clear(),
        // The callee, for error messages.
        Op::DICT_MERGE => {
            let callee = a.checked_sub(3)?;
            effects.reads.push(callee, callee + 1);
        }
        // The delegate, which throw and close forward to while suspended.
        Op::YIELD if ins.value(2) == YIELD_DELEGATED => {
            let delegate = a.checked_sub(1)?;
            effects.reads.push(delegate, a);
        }
        // The spec window: optional inputs, then closure cells.
        Op::MAKE_FUNCTION => {
            let spec = code.function_spec(ins.value(2))?;
            let end = spec
                .base
                .checked_add(spec.inputs.len())?
                .checked_add(spec.cells)?;
            effects.reads.push(spec.base, end);
            // The shared environment's slot: read (made on first use) and kept.
            if let Some(env) = &spec.env {
                effects.reads.push(env.slot, env.slot.checked_add(1)?);
            }
        }
        _ => {}
    }
    Some(effects)
}

/// What a control-flow edge writes before its target runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kill {
    /// Nothing: a branch that writes no register, or an exception raised mid-instruction.
    Nothing,
    /// The instruction's [`Effects::writes`].
    Writes,
    /// One register: a handler's exception destination, or the result a delegated `YIELD`
    /// delivers at its loop's exit when a thrown exception ends the delegate.
    Register(u32),
}

/// A control-flow edge to instruction `to`.
#[derive(Clone, Copy, Debug)]
pub struct Edge {
    /// Index of the target instruction.
    pub to: usize,
    /// What is written on the way.
    pub kill: Kill,
}

/// The control-flow graph of one unit: per instruction its effects and successors.
#[derive(Debug)]
pub struct Graph {
    /// Effects of each instruction.
    pub effects: Vec<Effects>,
    /// The successors of every instruction, back to back ([`Graph::edges`]).
    edges: Vec<Edge>,
    /// Where each instruction's successors start in `edges`, then their end.
    starts: Vec<u32>,
}

impl Graph {
    /// The graph of `code`, decoded as `instructions`.
    ///
    /// `None` when an operand or edge does not fit: a register at or above `framesize`, a jump
    /// or handler target that is not an instruction start.
    pub fn new<C: LiveCode + ?Sized>(code: &C, instructions: &[Instruction]) -> Option<Self> {
        let framesize = code.framesize();
        let exceptions = code.exceptions();
        let index_of = |pc: i64| {
            let pc = u32::try_from(pc).ok()?;
            instructions.binary_search_by_key(&pc, |ins| ins.pc).ok()
        };
        let mut touched = Vec::with_capacity(instructions.len());
        // Room for two successors per instruction: most have one, jumps and handlers add more.
        let mut out = Vec::with_capacity(instructions.len() * 2);
        let mut starts = Vec::with_capacity(instructions.len() + 1);
        for (index, ins) in instructions.iter().enumerate() {
            let effect = effects(ins, code)?;
            if effect.end() > framesize {
                cold_path();
                return None;
            }
            touched.push(effect);
            starts.push(u32::try_from(out.len()).ok()?);
            let terminator = matches!(
                ins.op,
                Op::JMP | Op::RETURN | Op::RETURN_NONE | Op::RAISE | Op::RERAISE | Op::ASSERT_FAIL
            );
            if !terminator && index + 1 < instructions.len() {
                // ITER_NEXT writes its item only when it jumps back into the loop body.
                let kill = if ins.op == Op::ITER_NEXT {
                    Kill::Nothing
                } else {
                    Kill::Writes
                };
                out.push(Edge {
                    to: index + 1,
                    kill,
                });
            }
            if let Some((target, _)) = ins.jump() {
                // SEND stores its result on both paths, ITER_NEXT on the jump; AITER_NEXT
                // jumps only when `anext` raises, before writing.
                let kill = if matches!(ins.op, Op::SEND | Op::ITER_NEXT) {
                    Kill::Writes
                } else {
                    Kill::Nothing
                };
                out.push(Edge {
                    to: index_of(target)?,
                    kill,
                });
            }
            // Allocation-free JS async iteration injects the item after the unpack jump;
            // a guarded native method call can bypass its jump to the ordinary await.
            let projected = match ins.op {
                Op::YIELD => projected_resume(instructions, index),
                Op::CALL_METHOD => projected_call(instructions, index),
                _ => None,
            };
            if let Some(to) = projected {
                out.push(Edge { to, kill: Kill::Writes });
            }
            if ins.op == Op::YIELD
                && ins.value(2) == YIELD_DELEGATED
                && let Some(send_index) = index.checked_sub(1)
                && let Some(send) = instructions.get(send_index)
                && send.op == Op::SEND
                && let Some((done, _)) = send.jump()
            {
                out.push(Edge {
                    to: index_of(done)?,
                    kill: Kill::Register(ins.value(0)),
                });
                // A narrow delegated YIELD resumes at its SEND, with the sent value in B.
                if ins.next - ins.pc == 1 {
                    out.push(Edge {
                        to: send_index,
                        kill: Kill::Writes,
                    });
                }
            }
            let covering = exceptions.partition_point(|entry| entry.end <= ins.pc);
            if let Some(entry) = exceptions.get(covering)
                && entry.start <= ins.pc
            {
                if entry.exc_dst >= framesize {
                    return None;
                }
                out.push(Edge {
                    to: index_of(i64::from(entry.target))?,
                    kill: Kill::Register(entry.exc_dst),
                });
            }
        }
        starts.push(u32::try_from(out.len()).ok()?);
        Some(Self {
            effects: touched,
            edges: out,
            starts,
        })
    }

    /// Successors of instruction `index`: fall-through, jump, delegation exits, exception
    /// handler.
    pub fn edges(&self, index: usize) -> &[Edge] {
        &self.edges[self.starts[index] as usize..self.starts[index + 1] as usize]
    }

    /// The registers edge `edge` from instruction `from` writes.
    pub fn written(&self, from: usize, edge: Edge) -> Ranges {
        match edge.kill {
            Kill::Nothing => Ranges::default(),
            Kill::Writes => self.effects[from].writes,
            Kill::Register(reg) => {
                let mut ranges = Ranges::default();
                ranges.push(reg, reg + 1);
                ranges
            }
        }
    }
}

/// One bit per temporary register (`nlocals .. framesize`), one row per instruction.
#[derive(Clone, Debug)]
pub struct TempSets {
    base: u32,
    words: usize,
    bits: Vec<u64>,
}

impl TempSets {
    /// `rows` empty sets over the temporaries of `code`.
    pub fn new<C: LiveCode + ?Sized>(code: &C, rows: usize) -> Self {
        Self::below(code, rows, code.framesize())
    }

    /// `rows` empty sets over the temporaries of `code` below register `limit` only.
    ///
    /// An analysis whose registers of interest all lie below `limit` stays exact, and its
    /// cost no longer depends on the `framesize` an untrusted unit claims. Inserting a
    /// register at or above the limit does nothing.
    pub fn below<C: LiveCode + ?Sized>(code: &C, rows: usize, limit: u32) -> Self {
        let top = limit.min(code.framesize());
        Self::over(rows, code.nlocals(), top)
    }

    fn over(rows: usize, base: u32, limit: u32) -> Self {
        let words = limit.saturating_sub(base).div_ceil(64) as usize;
        Self {
            base,
            words,
            bits: vec![0; rows * words],
        }
    }

    /// An empty row, for scratch use.
    pub fn scratch(&self) -> Vec<u64> {
        vec![0; self.words]
    }

    /// Row `row`.
    pub fn row(&self, row: usize) -> &[u64] {
        &self.bits[row * self.words..][..self.words]
    }

    /// Row `row`, mutably.
    pub fn row_mut(&mut self, row: usize) -> &mut [u64] {
        &mut self.bits[row * self.words..][..self.words]
    }

    /// Row `from` mutably and row `to` immutably, for a forward edge (`from < to`).
    fn forward_rows(&mut self, from: usize, to: usize) -> (&mut [u64], &[u64]) {
        debug_assert!(from < to);
        let words = self.words;
        let (head, tail) = self.bits.split_at_mut(to * words);
        (&mut head[from * words..][..words], &tail[..words])
    }

    /// Adds the temporaries of `start .. end` to `set` (those beyond the set are dropped).
    pub fn insert(&self, set: &mut [u64], start: u32, end: u32) {
        Self::fill_range(self.base, set, start, end, true);
    }

    /// Sets (`on`) or clears the bits `first .. last` of `set`, a word at a time.
    fn fill(set: &mut [u64], first: usize, last: usize, on: bool) {
        let mut bit = first;
        while bit < last {
            let word = bit / 64;
            let low = bit % 64;
            let high = (last - word * 64).min(64);
            let mask = if high - low == 64 {
                u64::MAX
            } else {
                ((1_u64 << (high - low)) - 1) << low
            };
            if on {
                set[word] |= mask;
            } else {
                set[word] &= !mask;
            }
            bit = word * 64 + high;
        }
    }

    /// Removes the temporaries of `start .. end` from `set` (`end` may lie beyond the frame).
    pub fn remove(&self, set: &mut [u64], start: u32, end: u32) {
        Self::fill_range(self.base, set, start, end, false);
    }

    fn fill_range(base: u32, set: &mut [u64], start: u32, end: u32, on: bool) {
        let end = end.min(base + set.len() as u32 * 64);
        let start = start.max(base);
        if start < end {
            Self::fill(set, (start - base) as usize, (end - base) as usize, on);
        }
    }

    /// The first temporary of `start .. end` in `set`.
    pub fn first_in(&self, set: &[u64], start: u32, end: u32) -> Option<u32> {
        let end = end.min(self.base + set.len() as u32 * 64);
        (start.max(self.base)..end).find(|&reg| {
            let bit = (reg - self.base) as usize;
            set[bit / 64] & (1 << (bit % 64)) != 0
        })
    }

    /// The bits of word `word` of a set starting at `base` that stand for registers in `ranges`.
    fn mask_word(base: u32, ranges: &Ranges, word: usize) -> u64 {
        let low = base + word as u32 * 64;
        let high = low + 64;
        ranges.iter().fold(0, |mask, (start, end)| {
            let start = start.max(low);
            let end = end.min(high);
            if start >= end {
                return mask;
            }
            let width = end - start;
            let bits = if width == 64 {
                u64::MAX
            } else {
                (1_u64 << width) - 1
            };
            mask | (bits << (start - low))
        })
    }

    /// The bits of word `word` of a set that stand for registers in `ranges`.
    fn mask(&self, ranges: &Ranges, word: usize) -> u64 {
        Self::mask_word(self.base, ranges, word)
    }

    /// The bits of word `word` of a set that stand for registers at or above `from`.
    const fn mask_from(&self, from: u32, word: usize) -> u64 {
        let low = self.base + word as u32 * 64;
        match from.checked_sub(low) {
            None | Some(0) => u64::MAX,
            Some(skip) if skip >= 64 => 0,
            Some(skip) => u64::MAX << skip,
        }
    }

    /// Adds to `target` the members of `source` at or above register `from`.
    pub fn union_from(&self, target: &mut [u64], source: &[u64], from: u32) {
        for (word, (target, source)) in target.iter_mut().zip(source).enumerate() {
            *target |= source & self.mask_from(from, word);
        }
    }

    /// Joins one forward edge into its target's rows, in place: `held ∪ written` into
    /// `target_held` and `dropped − written` into `target_dropped`; whether either grew.
    pub fn join_edge(
        &self,
        targets: (&mut [u64], &mut [u64]),
        held: &[u64],
        dropped: &[u64],
        written: &Ranges,
    ) -> bool {
        let (target_held, target_dropped) = targets;
        let mut grew = false;
        let targets = target_held.iter_mut().zip(target_dropped.iter_mut());
        let sources = held.iter().zip(dropped);
        for (word, ((target_held, target_dropped), (held, dropped))) in
            targets.zip(sources).enumerate()
        {
            let mask = self.mask(written, word);
            let held = held | mask;
            let dropped = dropped & !mask;
            grew |= (held & !*target_held) != 0 || (dropped & !*target_dropped) != 0;
            *target_held |= held;
            *target_dropped |= dropped;
        }
        grew
    }

    /// One past the highest register in `set`, or `nlocals` when it is empty.
    pub fn top(&self, set: &[u64]) -> u32 {
        set.iter()
            .enumerate()
            .rev()
            .find(|(_, word)| **word != 0)
            .map_or(self.base, |(index, word)| {
                self.base + index as u32 * 64 + (64 - word.leading_zeros())
            })
    }
}

/// The live-top table of `code`: for every code word, the number of leading frame registers
/// that may hold a live value while the instruction containing that word executes.
///
/// An entry is at least `nlocals` and at least one past every register the instruction
/// touches, and covers every temporary read later on some path (normal, exceptional or
/// through a delegation loop) before being written. `None` when the code does not decode or
/// an operand or edge does not fit the frame (the verifier reports those). Exact at any size:
/// runtime code that only needs a table to scan by asks [`bounded_live_tops`].
pub fn live_tops<C: LiveCode + ?Sized>(code: &C) -> Option<Vec<u16>> {
    let (instructions, graph, live) = solve(code, usize::MAX)?;
    top_table(code, &instructions, &graph, &live)
}

/// [`live_tops`], or `None` also when the analysis would hold more than [`MAX_SET_WORDS`]
/// words of sets: the caller then scans the whole frame.
pub fn bounded_live_tops<C: LiveCode + ?Sized>(code: &C) -> Option<Vec<u16>> {
    let (instructions, graph, live) = solve(code, MAX_SET_WORDS)?;
    top_table(code, &instructions, &graph, &live)
}

/// The most `u64` words of per-instruction register sets (8 MiB) an analysis of runtime code
/// builds: instructions times temporaries grows with the square of a code's size when its
/// temporaries live across it (a module body binding thousands of classes, a display of
/// thousands of calls), and so would the time to solve it. A larger code gets no sets: the
/// collector scans its whole frame and the recorder gives it up.
pub const MAX_SET_WORDS: usize = (8 * 1024 * 1024) / size_of::<u64>();

fn top_table<C: LiveCode + ?Sized>(
    code: &C,
    instructions: &[Instruction],
    graph: &Graph,
    live: &TempSets,
) -> Option<Vec<u16>> {
    let mut tops = vec![0; code.words().len()];
    for (index, ins) in instructions.iter().enumerate() {
        let top = live
            .top(live.row(index))
            .max(graph.effects[index].end())
            .max(code.nlocals());
        let top = u16::try_from(top).ok()?;
        tops[ins.pc as usize..ins.next as usize].fill(top);
    }
    Some(tops)
}

/// The backward may-liveness fixed point: per instruction, the temporaries live on entry.
/// `None` also when the sets would take more than `budget` words.
fn solve<C: LiveCode + ?Sized>(
    code: &C,
    budget: usize,
) -> Option<(Vec<Instruction>, Graph, TempSets)> {
    let instructions = decode(code.words()).ok()?;
    let temporaries = code.framesize().saturating_sub(code.nlocals());
    if instructions.len().checked_mul(temporaries.div_ceil(64) as usize)? > budget {
        return None;
    }
    let graph = Graph::new(code, &instructions)?;
    let mut live = TempSets::new(code, instructions.len());
    solve_graph(&graph, &mut live);
    Some((instructions, graph, live))
}

/// The words of a set that registers in `ranges` fall in, as a half-open word range (empty
/// for no range).
fn span(live: &TempSets, ranges: &Ranges) -> core::ops::Range<usize> {
    let mut low = usize::MAX;
    let mut high = 0;
    for (start, end) in ranges.iter() {
        let start = start.max(live.base);
        let end = end.min(live.base + live.words as u32 * 64);
        if start < end {
            low = low.min(((start - live.base) / 64) as usize);
            high = high.max((end - live.base).div_ceil(64) as usize);
        }
    }
    if low < high { low..high } else { 0..0 }
}

/// Reads, kills and successors apply independently to each word of the chosen register range.
///
/// A row is the union of its successors' rows less what each edge writes, plus what the
/// instruction reads; only the few words an edge writes or the instruction reads need a
/// mask, the others are a plain union.
///
/// One backward sweep writes each row directly from its already-solved forward successors
/// (straight-line code and forward branches). Code without a back edge is then done. A small
/// active prefix sweeps again until nothing changes; a large one keeps a bounded worklist
/// from there, so a loop revisits only the rows behind its back edges instead of the whole
/// code once per pass.
fn solve_graph(graph: &Graph, live: &mut TempSets) {
    /// Active-prefix rows up to which repeated sweeps are cheaper than building predecessor lists.
    const SWEEP_ROWS: usize = 512;
    let base = live.base;
    let words = live.words;
    let rows = graph.effects.len();
    if words == 0 || rows == 0 {
        return;
    }
    debug_assert!(live.bits.iter().all(|&word| word == 0));
    let mut last_back_edge: Option<usize> = None;
    for index in (0..rows).rev() {
        let mut initialized = false;
        for &edge in graph.edges(index) {
            if edge.to <= index {
                // Backward targets are still all-zero during the first sweep.
                last_back_edge.get_or_insert(index);
                continue;
            }
            let written = graph.written(index, edge);
            let killed = span(live, &written);
            let (row, successor) = live.forward_rows(index, edge.to);
            if !initialized {
                row.copy_from_slice(successor);
                for word in killed {
                    row[word] &= !TempSets::mask_word(base, &written, word);
                }
                initialized = true;
            } else {
                // An edge's writes kill only its own successor's bits.
                for word in killed.clone() {
                    row[word] |= successor[word] & !TempSets::mask_word(base, &written, word);
                }
                let (start, end) = (killed.start, killed.end);
                for (dst, &src) in row[..start].iter_mut().zip(&successor[..start]) {
                    *dst |= src;
                }
                for (dst, &src) in row[end..].iter_mut().zip(&successor[end..]) {
                    *dst |= src;
                }
            }
        }
        let reads = &graph.effects[index].reads;
        let read_span = span(live, reads);
        if !read_span.is_empty() {
            let row = live.row_mut(index);
            for word in read_span {
                row[word] |= TempSets::mask_word(base, reads, word);
            }
        }
    }
    let Some(last_back) = last_back_edge else {
        return;
    };
    // Rows above `last_back` have only forward edges into settled rows and never change again.
    let active = last_back + 1;
    let mut bits = vec![0_u64; words];
    let mut solve_row = |index: usize, live: &mut TempSets| -> bool {
        let edges = graph.edges(index);
        if let Some((&first, rest)) = edges.split_first() {
            let written = graph.written(index, first);
            let killed = span(live, &written);
            bits.copy_from_slice(live.row(first.to));
            for word in killed {
                bits[word] &= !TempSets::mask_word(base, &written, word);
            }
            for &edge in rest {
                let written = graph.written(index, edge);
                let killed = span(live, &written);
                let successor = live.row(edge.to);
                // An edge's writes kill only its own successor's bits.
                for word in killed.clone() {
                    bits[word] |= successor[word] & !TempSets::mask_word(base, &written, word);
                }
                let (start, end) = (killed.start, killed.end);
                for (bits, &successor) in bits[..start].iter_mut().zip(&successor[..start]) {
                    *bits |= successor;
                }
                for (bits, &successor) in bits[end..].iter_mut().zip(&successor[end..]) {
                    *bits |= successor;
                }
            }
        } else {
            bits.fill(0);
        }
        let reads = &graph.effects[index].reads;
        for word in span(live, reads) {
            bits[word] |= TempSets::mask_word(base, reads, word);
        }
        let row = live.row_mut(index);
        if *row == *bits {
            return false;
        }
        row.copy_from_slice(&bits);
        true
    };
    if active <= SWEEP_ROWS {
        let mut changed = true;
        while changed {
            changed = false;
            for index in (0..active).rev() {
                changed |= solve_row(index, live);
            }
        }
        return;
    }
    // Predecessors within `0..active`, back to back: whom a changed row puts back on the
    // worklist. No row at or above `active` has an edge into `0..active`.
    let mut preds_at = vec![0_u32; active + 1];
    let mut edge_count = 0_usize;
    for from in 0..active {
        for edge in graph.edges(from) {
            if edge.to < active {
                preds_at[edge.to + 1] += 1;
                edge_count += 1;
            }
        }
    }
    let mut total = 0;
    for at in &mut preds_at {
        total += *at;
        *at = total;
    }
    let mut next = preds_at.clone();
    let mut preds = vec![0_u32; edge_count];
    for from in 0..active {
        for edge in graph.edges(from) {
            if edge.to < active {
                preds[next[edge.to] as usize] = from as u32;
                next[edge.to] += 1;
            }
        }
    }
    // After the sweep, only a row that read a later-solved successor (a back edge) can be
    // stale.
    let mut dirty: Vec<bool> = (0..active)
        .map(|index| graph.edges(index).iter().any(|edge| edge.to <= index))
        .collect();
    let mut end = active;
    while end > 0 {
        let mut next_end = 0;
        for index in (0..end).rev() {
            if !core::mem::take(&mut dirty[index]) || !solve_row(index, live) {
                continue;
            }
            for &pred in &preds[preds_at[index] as usize..preds_at[index + 1] as usize] {
                let pred = pred as usize;
                dirty[pred] = true;
                // A predecessor at or after this row was already passed in this sweep.
                if pred >= index {
                    next_end = next_end.max(pred + 1);
                }
            }
        }
        end = next_end;
    }
}

/// Per-instruction live-register sets of one code object, from [`live_sets`].
///
/// Row `i` is the set of registers live on entry to instruction `i` (the instruction
/// starting at <code>[LiveSets::pc](i)</code>): every fixed slot `0 .. nlocals`, plus each
/// temporary that some path from that instruction (normal, exceptional or through a
/// delegation loop) reads before writing it. Fixed slots are always members: frame
/// introspection (`f_locals`, tracebacks, `locals()`), cells and the namespace slot read them
/// implicitly, so a snapshot must keep them. Temporaries are stored as one bit each from
/// `nlocals`, `words` `u64`s per row. [`js_local_sets`] instead uses the same representation
/// for just the fixed slots: no implicit prefix (`nlocals() == 0`), one bit per local.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSets {
    nlocals: u32,
    framesize: u32,
    words: usize,
    pcs: Vec<u32>,
    bits: Vec<u64>,
    loops: Vec<(u32, usize)>,
    // Word indices whose JS collector row additionally covers a write-only
    // destination. Only a safepoint inside the instruction needs those bits.
    output_only: Box<[(usize, u64)]>,
}

impl LiveSets {
    /// Number of instructions (rows).
    pub const fn len(&self) -> usize {
        self.pcs.len()
    }

    /// Whether the code has no instructions.
    pub const fn is_empty(&self) -> bool {
        self.pcs.is_empty()
    }

    /// Fixed slots: registers below this are always live.
    pub const fn nlocals(&self) -> u32 {
        self.nlocals
    }

    /// Frame slots: no register at or above this is ever live.
    pub const fn framesize(&self) -> u32 {
        self.framesize
    }

    /// Start PC of instruction `index` (the `WIDE` prefix's PC for a wide instruction).
    pub fn pc(&self, index: usize) -> u32 {
        self.pcs[index]
    }

    /// The row of the instruction starting at `pc`, `None` when no instruction starts there.
    pub fn index_of(&self, pc: u32) -> Option<usize> {
        self.pcs.binary_search(&pc).ok()
    }

    /// The row of the instruction that contains code word `pc` (its start, a `WIDE` prefix,
    /// core word or X word), `None` before the first instruction.
    pub fn row_containing(&self, pc: u32) -> Option<usize> {
        self.pcs
            .partition_point(|&start| start <= pc)
            .checked_sub(1)
    }

    /// The temporary bits of row `index`: bit `b` of word `w` is register
    /// `nlocals + 64 * w + b`.
    pub fn temporaries(&self, index: usize) -> &[u64] {
        &self.bits[index * self.words..][..self.words]
    }

    /// JS snapshot input word, excluding output slots a partially completed
    /// instruction makes collectible but a replay at its start does not read.
    /// Other kinds of sets have no such refinement.
    pub fn input_word(&self, index: usize, word: usize) -> u64 {
        let at = index * self.words + word;
        let outputs = self.output_only.binary_search_by_key(&at, |&(w, _)| w)
            .map_or(0, |i| self.output_only[i].1);
        self.bits[at] & !outputs
    }

    /// Like `contains`, but a JS side exit need not reconstruct an old binding
    /// solely because the resumed instruction is about to overwrite its slot.
    pub fn needs_input(&self, index: usize, reg: u32) -> bool {
        if reg < self.nlocals {
            return true;
        }
        let bit = (reg - self.nlocals) as usize;
        reg < self.framesize && self.input_word(index, bit / 64) & (1 << (bit % 64)) != 0
    }

    /// Calls `dead` with each register below `end`, ascending, that [`Self::needs_input`]
    /// reports not needed at row `index`: one [`Self::input_word`] per 64 registers and one
    /// step per dead register, instead of a lookup per register.
    pub fn for_each_dead_input(&self, index: usize, end: u32, mut dead: impl FnMut(u32)) {
        let live_end = end.min(self.framesize);
        let mut reg = self.nlocals;
        while reg < live_end {
            let word_index = ((reg - self.nlocals) / 64) as usize;
            let word_start = self.nlocals + word_index as u32 * 64;
            let word_end = (word_start + 64).min(live_end);
            // The bits of the registers `reg..word_end` within the word.
            let (low, high) = (reg - word_start, word_end - word_start);
            let below_high = if high == 64 { u64::MAX } else { (1 << high) - 1 };
            let mut bits = !self.input_word(index, word_index) & below_high & !((1 << low) - 1);
            while bits != 0 {
                dead(word_start + bits.trailing_zeros());
                bits &= bits - 1;
            }
            reg = word_end;
        }
        for r in live_end.max(self.nlocals)..end {
            dead(r);
        }
    }

    /// Whether register `reg` is live on entry to instruction `index`.
    pub fn contains(&self, index: usize, reg: u32) -> bool {
        if reg < self.nlocals {
            return true;
        }
        let bit = (reg - self.nlocals) as usize;
        reg < self.framesize && self.temporaries(index)[bit / 64] & (1 << (bit % 64)) != 0
    }

    /// The live registers of row `index`, ascending: fixed slots, then live temporaries.
    pub fn registers(&self, index: usize) -> impl Iterator<Item = u32> + '_ {
        (0..self.framesize).filter(move |&reg| self.contains(index, reg))
    }

    /// One past the highest live register of row `index` (at least `nlocals`).
    pub fn top(&self, index: usize) -> u32 {
        self.temporaries(index)
            .iter()
            .enumerate()
            .rev()
            .find(|(_, word)| **word != 0)
            .map_or(self.nlocals, |(word_index, word)| {
                self.nlocals + word_index as u32 * 64 + (64 - word.leading_zeros())
            })
    }

    /// Loop headers with their rows: `(header pc, row index)`, ascending by PC; the live set
    /// on entry to the header is the set live around the back edge.
    pub fn loop_headers(&self) -> &[(u32, usize)] {
        &self.loops
    }
}

/// The per-instruction live-register sets of `code`, with per-loop-header sets
/// (codegen.md §1.3.1).
///
/// Same analysis as [`live_tops`], kept per register instead of reduced to a top. `None` when
/// the code does not decode or an operand, edge or loop header does not fit (the verifier
/// rejects such code), or when the sets would take more than [`MAX_SET_WORDS`] words.
pub fn live_sets<C: LiveCode + ?Sized>(code: &C) -> Option<LiveSets> {
    let (instructions, _, live) = solve(code, MAX_SET_WORDS)?;
    finish_sets(&instructions, code.loops(), code.framesize(), live)
}

/// [`live_sets`] and [`bounded_live_tops`] from one solve: a recorder that asks for the sets
/// reads the tops of the same code for its snapshots. The projections fail independently.
pub fn live_sets_and_tops<C: LiveCode + ?Sized>(code: &C) -> (Option<LiveSets>, Option<Vec<u16>>) {
    let Some((instructions, graph, live)) = solve(code, MAX_SET_WORDS) else {
        return (None, None);
    };
    let tops = top_table(code, &instructions, &graph, &live);
    (finish_sets(&instructions, code.loops(), code.framesize(), live), tops)
}

fn finish_sets(
    instructions: &[Instruction],
    loops: &[u32],
    limit: u32,
    live: TempSets,
) -> Option<LiveSets> {
    let pcs: Vec<u32> = instructions.iter().map(|ins| ins.pc).collect();
    let loops = loops
        .iter()
        .map(|&pc| Some((pc, pcs.binary_search(&pc).ok()?)))
        .collect::<Option<Vec<_>>>()?;
    Some(LiveSets {
        nlocals: live.base,
        framesize: limit,
        words: live.words,
        pcs,
        bits: live.bits,
        loops,
        output_only: Box::default(),
    })
}

/// The per-instruction collector sets of `code` (codegen.md §1.3.1, "Collector sets"): row `i`
/// holds the temporaries the collector reports for a frame executing instruction `i`.
///
/// That is the live-in set of [`live_sets`], plus every register the instruction reads or
/// writes and a call's header `B-4 .. B`, minus a call's own result register `A` when the
/// instruction does not also read it: the vm writes that register only after the callee
/// returns, so its old value is dead while the call runs. That holds as well when `A` is one
/// of the two header words only a pushed callee writes (`B-4 .. B-2`, `CallerBase` and
/// `FrameRet`); the callee `B-2` and the rest of the header stay. Fixed slots are always
/// members. `None` exactly when [`live_sets`] is.
pub fn collector_sets<C: LiveCode + ?Sized>(code: &C) -> Option<LiveSets> {
    let (instructions, graph, live) = solve(code, MAX_SET_WORDS)?;
    collector_rows(code, &instructions, &graph, live)
}

/// Computes both maps a stack scan needs when the loaded unit has no live-top table: the
/// sets and [`bounded_live_tops`].
///
/// They share the graph and its solved rows; compute the tops before modifying the rows
/// for collection. The projections can fail independently (e.g. an invalid loop header
/// prevents constructing sets but not tops).
pub fn collector_sets_and_tops<C: LiveCode + ?Sized>(
    code: &C,
) -> (Option<LiveSets>, Option<Vec<u16>>) {
    let Some((instructions, graph, live)) = solve(code, MAX_SET_WORDS) else {
        return (None, None);
    };
    let tops = top_table(code, &instructions, &graph, &live);
    (collector_rows(code, &instructions, &graph, live), tops)
}

fn collector_rows<C: LiveCode + ?Sized>(
    code: &C,
    instructions: &[Instruction],
    graph: &Graph,
    mut live: TempSets,
) -> Option<LiveSets> {
    for (index, ins) in instructions.iter().enumerate() {
        let base = live.base;
        let row = live.row_mut(index);
        let effects = &graph.effects[index];
        collector_writes(ins, effects, base, row);
        // A temporary result is private staging, not a named assignment target: the
        // handler writes a temporary call result before reading it. Keep the historical
        // temporary contract, also when A is the caller-owned B-4 of a NO_SELF call.
        if let Some((start, end)) = effects.header {
            let result = ins.value(0);
            if !(start + 2..end).contains(&result)
                && !effects.reads.iter().any(|(lo, hi)| (lo..hi).contains(&result))
            {
                TempSets::fill_range(base, row, result, result + 1, false);
            }
        }
    }
    finish_sets(instructions, code.loops(), code.framesize(), live)
}

/// Add registers a helper may populate before it finishes. Never remove a live-in bit:
/// when a call throws, the unwinder writes `exc_dst`, not the call's result.
fn collector_writes(ins: &Instruction, effects: &Effects, base: u32, row: &mut [u64]) {
    if let Some((start, end)) = effects.header {
        // The sole ordinary write, A, happens on return. The header survives unless A
        // occupies B-4 or B-3, which are only populated by a pushed callee.
        let result = ins.value(0);
        if (start..start + 2).contains(&result) {
            TempSets::fill_range(base, row, start, result, true);
            TempSets::fill_range(base, row, result + 1, end, true);
        } else {
            TempSets::fill_range(base, row, start, end, true);
        }
    } else {
        for (start, end) in effects.writes.iter() {
            TempSets::fill_range(base, row, start, end, true);
        }
    }
}

/// Collector and snapshot mask over *only* `0 .. nlocals` of an eligible ordinary JS
/// function.
///
/// The caller checks the frontend eligibility flag. This is the same backward analysis as
/// [`collector_sets`], over disjoint bits: no temporary rows are duplicated. Owned cells are
/// implicit reads at arbitrary PCs, including on closure and callback paths that have no
/// register operand; closure-tuple entries are not frame slots.
///
/// `None` asks the caller to retain all fixed slots. In particular, bound both the decoded
/// graph and the cached mask for unusually large functions rather than allocating either
/// in proportion to an unchecked product of bytecode size and local count.
pub fn js_local_sets<C: LiveCode + ?Sized>(code: &C, cells: &[CellDesc]) -> Option<LiveSets> {
    const MAX_CODE_WORDS: usize = 64 * 1024;
    let limit = code.nlocals();
    if limit == 0
        || limit > code.framesize()
        || code.framesize() > MAX_FRAMESIZE
        || code.words().len() > MAX_CODE_WORDS
    {
        return None;
    }
    let instructions = decode(code.words()).ok()?;
    let words = limit.div_ceil(64) as usize;
    let mask_words = instructions.len().checked_mul(words)?;
    if mask_words > MAX_SET_WORDS || code.loops().len() > instructions.len() {
        return None;
    }
    let max_extras = (MAX_SET_WORDS - mask_words) * size_of::<u64>() / size_of::<(usize, u64)>();
    for ins in &instructions {
        // These operations depend on a namespace or resumable frame, outside this analysis.
        // A method-lookup window reserves its middle word but doesn't actually write it;
        // the JS emitter places these windows above locals.
        if matches!(
            ins.op,
            Op::LOAD_NAME | Op::STORE_NAME | Op::DELETE_NAME | Op::IMPORT_STAR
                | Op::LOAD_LOCALS | Op::YIELD | Op::RESUME
        ) || (matches!(ins.op, Op::LOAD_METHOD | Op::JS_LOAD_METHOD | Op::LOAD_SUPER_METHOD)
            && ins.value(0) + 1 < limit)
        {
            return None;
        }
    }
    let graph = Graph::new(code, &instructions)?;
    let mut live = TempSets::over(instructions.len(), 0, limit);
    let mut pinned = Vec::new();
    for slot in cells.iter().filter_map(|cell| cell.source.local_slot()) {
        if slot >= limit {
            return None;
        }
        if pinned.is_empty() {
            pinned = live.scratch();
        }
        live.insert(&mut pinned, slot, slot + 1);
    }

    solve_graph(&graph, &mut live);
    let mut writes = live.scratch();
    let mut output_only = Vec::new();
    for (index, ins) in instructions.iter().enumerate() {
        writes.fill(0);
        collector_writes(ins, &graph.effects[index], 0, &mut writes);
        // Rounding up to a full word may have included a few temporaries.
        TempSets::fill_range(0, &mut writes, limit, u32::MAX, false);
        let row = live.row_mut(index);
        for (bits, cells) in row.iter_mut().zip(&pinned) {
            *bits |= cells;
        }
        TempSets::fill_range(0, row, limit, u32::MAX, false);
        for (word, (&written, bits)) in writes.iter().zip(row).enumerate() {
            let extra = written & !*bits;
            if extra != 0 {
                if output_only.len() == max_extras {
                    return None;
                }
                output_only.push((index * words + word, extra));
                *bits |= extra;
            }
        }
    }
    let mut sets = finish_sets(&instructions, code.loops(), limit, live)?;
    sets.output_only = output_only.into_boxed_slice();
    Some(sets)
}

/// What wrote a temporary on every path to an instruction ([`origins`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    /// Paths disagree, some path writes nothing, or a call's frame header overwrote it.
    Unknown,
    /// The exception a handler receives: the `exc_dst` of the exception-table entry.
    Caught,
    /// An instruction with this opcode.
    Op(Op),
}

/// Per-instruction [`Origin`]s of every temporary of one code object, from [`origins`].
#[derive(Clone, Debug)]
pub struct Origins {
    nlocals: u32,
    temps: usize,
    pcs: Vec<u32>,
    rows: Vec<Origin>,
}

impl Origins {
    /// The row of the instruction starting at `pc`, `None` when no instruction starts there.
    pub fn index_of(&self, pc: u32) -> Option<usize> {
        self.pcs.binary_search(&pc).ok()
    }

    /// What wrote register `reg` on every path to instruction `index`; [`Origin::Unknown`]
    /// for fixed slots, registers outside the frame and unreachable instructions.
    pub fn origin(&self, index: usize, reg: u32) -> Origin {
        reg.checked_sub(self.nlocals)
            .map(|temp| temp as usize)
            .filter(|&temp| temp < self.temps)
            .map_or(Origin::Unknown, |temp| self.rows[index * self.temps + temp])
    }
}

/// The forward must-analysis behind `frame.f_lineno` jumps.
///
/// For each instruction and temporary, it finds the opcode that wrote the temporary on every path reaching the instruction
/// (normal, exceptional and delegation edges of [`Graph`]).
///
/// A jump between two instructions keeps a temporary's meaning when both see the same
/// origin, the way CPython compares the kinds of its stack entries (an iterator, a caught
/// exception, a context manager's exit). `None` when the code does not decode or an edge
/// does not fit.
pub fn origins<C: LiveCode + ?Sized>(code: &C) -> Option<Origins> {
    let instructions = decode(code.words()).ok()?;
    let graph = Graph::new(code, &instructions)?;
    let nlocals = code.nlocals();
    let temps = code.framesize().saturating_sub(nlocals) as usize;
    let mut rows = vec![Origin::Unknown; instructions.len() * temps];
    let mut reached = vec![false; instructions.len()];
    let mut work = Vec::new();
    if !instructions.is_empty() {
        reached[0] = true;
        work.push(0);
    }
    let mut out = vec![Origin::Unknown; temps];
    let set = |out: &mut [Origin], start: u32, end: u32, origin: Origin| {
        for reg in start.max(nlocals)..end {
            if let Some(slot) = out.get_mut((reg - nlocals) as usize) {
                *slot = origin;
            }
        }
    };
    while let Some(index) = work.pop() {
        let ins = &instructions[index];
        for &edge in graph.edges(index) {
            out.copy_from_slice(&rows[index * temps..][..temps]);
            if let Some((start, end)) = graph.effects[index].header {
                set(&mut out, start, end, Origin::Unknown);
            }
            let handler = |reg: u32| {
                code.exceptions().iter().any(|entry| {
                    entry.exc_dst == reg
                        && (entry.start..entry.end).contains(&ins.pc)
                        && entry.target == instructions[edge.to].pc
                })
            };
            let origin = match edge.kill {
                Kill::Register(reg) if handler(reg) => Origin::Caught,
                _ => Origin::Op(ins.op),
            };
            for (start, end) in graph.written(index, edge).iter() {
                set(&mut out, start, end, origin);
            }
            let target = &mut rows[edge.to * temps..][..temps];
            if reached[edge.to] {
                let mut changed = false;
                for (slot, &new) in target.iter_mut().zip(&out) {
                    if *slot != new && *slot != Origin::Unknown {
                        *slot = Origin::Unknown;
                        changed = true;
                    }
                }
                if changed {
                    work.push(edge.to);
                }
            } else {
                target.copy_from_slice(&out);
                reached[edge.to] = true;
                work.push(edge.to);
            }
        }
    }
    Some(Origins {
        nlocals,
        temps,
        pcs: instructions.iter().map(|ins| ins.pc).collect(),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use abi::{Ins, Op};

    use super::{
        Origin, bounded_live_tops, collector_sets, collector_sets_and_tops, js_local_sets,
        live_sets, live_sets_and_tops, live_tops, origins,
    };
    use crate::code::{
        CellDesc, CellSource, CodeFlags, CodeUnit, ExceptionEntry, Location, NameIdx, PositionEntry,
        Sites,
    };

    fn unit(nlocals: u32, framesize: u32, code: Vec<Ins>) -> CodeUnit {
        CodeUnit {
            name: "f".into(),
            qualname: "f".into(),
            filename: "live.py".into(),
            first_line: 1,
            flags: CodeFlags::OPTIMIZED,
            argcount: 0,
            posonly: 0,
            kwonly: 0,
            nlocals,
            framesize,
            code,
            consts: Vec::new(),
            children: Vec::new(),
            names: Vec::new(),
            slot_names: Vec::new(),
            virtual_tuples: Vec::new(),
            membership: Vec::new(),
            cells: Vec::new(),
            sites: Sites::default(),
            exceptions: Vec::new(),
            positions: vec![PositionEntry {
                pc: 0,
                location: Location::line(1),
            }],
            loops: Vec::new(),
            docstring: None,
            live_tops: Vec::new(),
        }
    }

    #[test]
    fn a_temporary_is_live_from_its_write_to_its_last_read() {
        let code = unit(
            1,
            4,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 3, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::ad(Op::MOVE, 0, 2),
                Ins::ad(Op::MOVE, 0, 3),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        // r3 lives from pc 1 to pc 4; r2 from pc 2 to pc 3.
        assert_eq!(live_tops(&code), Some(vec![1, 4, 4, 4, 4, 1]));
    }

    #[test]
    fn sets_past_the_budget_are_refused_and_tops_stay_exact() {
        // 1103 rows of 1016 words (65_000 frame registers): more than `MAX_SET_WORDS`.
        let mut words = vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::LOAD_NONE, 2, 0)];
        words.extend((0..1099).map(|_| Ins::ad(Op::LOAD_NONE, 3, 0)));
        words.push(Ins::ad(Op::MOVE, 0, 2));
        words.push(Ins::ad(Op::RETURN_NONE, 0, 0));
        let code = unit(1, 65_000, words);
        assert_eq!(live_sets(&code), None);
        assert_eq!(collector_sets(&code), None);
        assert_eq!(bounded_live_tops(&code), None);
        let tops = live_tops(&code).expect("exact tops at any size");
        // r2 lives from its write to the MOVE; each LOAD_NONE touches r3.
        assert_eq!((tops[0], tops[1], tops[2], tops[1101], tops[1102]), (1, 3, 4, 3, 1));
    }

    #[test]
    fn projected_resume_keeps_fast_path_temporary_alive() {
        let code = unit(
            1,
            6,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 5, 0),
                Ins::abc(Op::YIELD, 0, 1, crate::opflags::YIELD_JS_AWAIT_NEXT_ITEM as u8),
                Ins::aj(Op::JMP, 0, 1),
                Ins::ad(Op::RETURN, 5, 0),
                Ins::ad(Op::LOAD_NONE, 5, 0),
                Ins::ad(Op::RETURN, 5, 0),
            ],
        );
        // Only the fast continuation reads the old r5: the ordinary path reuses its slot.
        // If the scheduler edge is omitted r5 is lost at suspension.
        assert_eq!(live_tops(&code).expect("valid liveness graph")[2], 6);
    }

    #[test]
    fn a_handler_keeps_what_it_reads_alive_across_its_region() {
        let mut code = unit(
            1,
            4,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 1, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
                Ins::ad(Op::EXC_ENTER, 3, 2),
                Ins::ad(Op::MOVE, 0, 1),
                Ins::ad(Op::RERAISE, 2, 0),
            ],
        );
        code.exceptions.push(ExceptionEntry {
            start: 2,
            end: 3,
            target: 4,
            exc_dst: 2,
        });
        // r1 is read by the handler, so it is live in the region; r2 is the exception
        // destination, written by the unwinder, live from the handler on.
        let tops = live_tops(&code).expect("valid code");
        assert_eq!(
            tops[2], 3,
            "LOAD_NONE r2 writes r2 while r1 is live for the handler"
        );
        assert_eq!(tops[4], 4, "EXC_ENTER touches r3 and reads r2");
        assert_eq!(tops[6], 3, "RERAISE reads r2 only");
    }

    #[test]
    fn origins_follow_every_path_and_mark_caught_exceptions() {
        let mut code = unit(
            1,
            4,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 1, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
                Ins::ad(Op::EXC_ENTER, 3, 2),
                Ins::ad(Op::MOVE, 0, 1),
                Ins::ad(Op::RERAISE, 2, 0),
            ],
        );
        code.exceptions.push(ExceptionEntry {
            start: 2,
            end: 3,
            target: 4,
            exc_dst: 2,
        });
        let found = origins(&code).expect("valid code");
        let at = |pc| found.index_of(pc).expect("an instruction start");
        assert_eq!(found.origin(at(1), 1), Origin::Unknown, "not written yet");
        assert_eq!(found.origin(at(3), 1), Origin::Op(Op::LOAD_NONE));
        assert_eq!(found.origin(at(3), 2), Origin::Op(Op::LOAD_NONE));
        // The exceptional edge from pc 2 delivers the exception into r2 before LOAD_NONE
        // completes.
        assert_eq!(found.origin(at(4), 2), Origin::Caught);
        assert_eq!(found.origin(at(4), 1), Origin::Op(Op::LOAD_NONE));
        assert_eq!(found.origin(at(5), 3), Origin::Op(Op::EXC_ENTER));
        assert_eq!(
            found.origin(at(5), 0),
            Origin::Unknown,
            "fixed slots are not tracked"
        );
    }

    #[test]
    fn live_sets_list_fixed_slots_and_exactly_the_live_temporaries() {
        let code = unit(
            1,
            4,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 3, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::ad(Op::MOVE, 0, 2),
                Ins::ad(Op::MOVE, 0, 3),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        let sets = live_sets(&code).expect("valid code");
        let rows: Vec<Vec<u32>> = (0..sets.len())
            .map(|i| sets.registers(i).collect())
            .collect();
        // Live on entry: r3 before its read at pc 4, r2 before pc 3; a write-only target is
        // not live before its write.
        assert_eq!(
            rows,
            vec![
                vec![0],
                vec![0],
                vec![0, 3],
                vec![0, 2, 3],
                vec![0, 3],
                vec![0]
            ]
        );
        assert_eq!(sets.top(3), 4);
        assert_eq!(sets.index_of(4), Some(4));
        assert!(sets.loop_headers().is_empty());
    }

    /// The collector-set row of the call at word 3 of `LOAD_NONE r4; LOAD_NONE r6;
    /// <call> A, 6, count; X; MOVE r0, A; RETURN_NONE` (header `r2 .. r6`, callee r4).
    fn call_row(call: Op, result: u8, count: u8) -> Vec<u32> {
        let code = unit(
            1,
            10,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 4, 0),
                Ins::ad(Op::LOAD_NONE, 6, 0),
                Ins::abc(call, result, 6, count),
                Ins::x(0),
                Ins::ad(Op::MOVE, 0, u16::from(result)),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        let sets = collector_sets(&code).expect("valid code");
        sets.registers(sets.index_of(3).expect("the call"))
            .collect()
    }

    #[test]
    fn collector_sets_drop_a_result_in_the_callee_written_header_words() {
        // `B-4` and `B-3` (CallerBase, FrameRet) are written only by a pushed callee; a
        // `NO_SELF` method call's callee frame starts at `B+1`, leaving `B-4` to the caller.
        for (call, count) in [(Op::CALL, 1), (Op::CALL_KW, 1), (Op::CALL_METHOD, 0)] {
            for result in [2_u8, 3] {
                let row = call_row(call, result, count);
                let result = u32::from(result);
                assert!(!row.contains(&result), "{call:?} A = r{result}: {row:?}");
                // The callee, the rest of the header and the first argument (a method call's
                // receiver slot) stay.
                let kept = [4, 5, 6].into_iter().filter(|&reg| reg != result);
                assert!(
                    kept.clone().all(|reg| row.contains(&reg)),
                    "{call:?} A = r{result}: {row:?}"
                );
            }
        }
    }

    #[test]
    fn collector_sets_drop_a_running_calls_result_but_keep_its_window() {
        // `r1 = r4()`: A = r1, window B = r6 (header r2 .. r6, callee r4), no arguments; r1
        // held a dead value before the call.
        let code = unit(
            1,
            8,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 1, 0),
                Ins::ad(Op::LOAD_NONE, 4, 0),
                Ins::abc(Op::CALL, 1, 6, 0),
                Ins::x(0),
                Ins::ad(Op::MOVE, 0, 1),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        let sets = collector_sets(&code).expect("valid code");
        let live = live_sets(&code).expect("valid code");
        let call = sets.index_of(3).expect("the call");
        let rows: Vec<u32> = sets.registers(call).collect();
        // The header (callee included) stays; the result register r1, written only when the
        // call returns, is not reported while it runs.
        assert!(!rows.contains(&1), "the result A: {rows:?}");
        assert!(
            (2..6).all(|reg| rows.contains(&reg)),
            "the header: {rows:?}"
        );
        // Every row covers its live-in set and stays within its live top.
        let tops = live_tops(&code).expect("valid code");
        for row in 0..sets.len() {
            assert!(
                live.registers(row).all(|reg| sets.contains(row, reg)),
                "row {row} covers its live-in registers"
            );
            let top = u32::from(tops[sets.pc(row) as usize]);
            assert!(sets.top(row) <= top, "row {row} within its live top");
        }
    }

    #[test]
    fn combined_stack_maps_keep_the_top_of_a_call_with_a_dead_high_result() {
        let mut code = unit(
            1,
            8,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 4, 0),
                Ins::abc(Op::CALL, 7, 6, 0),
                Ins::x(0),
                Ins::ad(Op::RETURN, 7, 0),
            ],
        );
        let (sets, tops) = collector_sets_and_tops(&code);
        let sets = sets.expect("valid code");
        let tops = tops.expect("valid tops");
        // Both words of the call cover r7, but it is not a GC root during the call.
        assert_eq!(&tops[2..4], &[8, 8]);
        assert_eq!(sets.top(sets.index_of(2).expect("call")), 6);
        // The recorder's pair is the two separate analyses.
        assert_eq!(live_sets_and_tops(&code), (live_sets(&code), Some(tops.clone())));

        code.loops.push(3); // X word, not an instruction start.
        assert_eq!(collector_sets_and_tops(&code), (None, Some(tops.clone())));
        assert_eq!(live_sets_and_tops(&code), (None, Some(tops)));
    }

    #[test]
    fn js_call_keeps_the_old_result_only_when_an_exception_path_needs_it() {
        let mut code = unit(
            3,
            9,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::CALL, 0, 7, 0),
                Ins::x(0),
                Ins::ad(Op::RETURN, 0, 0),
                Ins::ad(Op::EXC_ENTER, 8, 2),
                Ins::abc(Op::ADDVV, 8, 0, 1),
                Ins::ad(Op::RETURN, 8, 0),
            ],
        );
        code.exceptions.push(ExceptionEntry {
            start: 1,
            end: 3,
            target: 4,
            exc_dst: 2,
        });
        let sets = js_local_sets(&code, &[]).expect("local sets");
        let call = sets.index_of(1).expect("call instruction");
        assert_eq!(
            sets.row_containing(2),
            Some(call),
            "suspended caller's X word"
        );
        // The call may fail before writing r0. Only the handler reads the old r0 and r1;
        // the incoming exception overwrites r2 before the handler reads it.
        assert_eq!(sets.registers(call).collect::<Vec<_>>(), [0, 1]);
        assert!(sets.contains(sets.index_of(4).expect("exception handler"), 2));
        assert!(sets.needs_input(call, 0), "old result is an exceptional input");

        code.exceptions.clear();
        let sets = js_local_sets(&code, &[]).expect("local sets");
        assert_eq!(sets.top(call), 0, "success writes r0 only after the call");
        assert!(sets.contains(sets.index_of(3).expect("normal return"), 0));
    }

    #[test]
    fn js_owned_cells_stay_roots_and_closure_indices_are_not_slots() {
        let mut code = unit(
            65,
            67,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::DICT_MERGE, 65, 66),
                Ins::abc(Op::UNPACK, 0, 65, 2),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        for source in [
            CellSource::Slot(2),
            CellSource::LazySlot(64),
            CellSource::Closure(0),
        ] {
            code.cells.push(CellDesc {
                name: NameIdx::new(0),
                source,
                constant: false,
            });
        }
        let sets = js_local_sets(&code, &code.cells).expect("local sets");
        let row = |index| sets.registers(index).collect::<Vec<_>>();
        assert_eq!(row(0), [2, 62, 64], "DICT_MERGE's implicit callee (A-3)");
        assert_eq!(row(1), [2, 62, 64]);
        assert_eq!(
            row(2),
            [0, 1, 2, 64],
            "a helper may have written part of UNPACK"
        );
        assert!(!sets.needs_input(2, 0), "UNPACK does not read the old destination");
        assert!(sets.needs_input(2, 2), "captured cells remain observable inputs");
        // The word-at-a-time walk reports exactly the registers `needs_input` rejects, past
        // the frame and across the 64-register word boundary included.
        for index in 0..sets.len() {
            for end in [0, 1, 3, 63, 64, 65, 66, 67, 70] {
                let mut dead = Vec::new();
                sets.for_each_dead_input(index, end, |reg| dead.push(reg));
                let expected: Vec<u32> = (0..end).filter(|&reg| !sets.needs_input(index, reg)).collect();
                assert_eq!(dead, expected, "row {index} below {end}");
            }
        }
        assert_eq!(sets.input_word(2, 1), 1, "preserve a cell in the second word");
        assert_eq!(
            row(3),
            [2, 64],
            "only frame-owned cell descriptors pin slots"
        );
        assert_eq!(sets.top(1), 65, "no padded bits from temporaries");
    }

    #[test]
    fn js_local_sets_decline_unsupported_and_oversized_code() {
        let mut code = unit(1, 1, vec![Ins::ad(Op::LOAD_LOCALS, 0, 0)]);
        assert!(js_local_sets(&code, &[]).is_none());
        code.code[0] = Ins::abc(Op::CALL, 0, 4, 0); // missing X word
        assert!(js_local_sets(&code, &[]).is_none());
        code.code = vec![Ins::ad(Op::NOP, 0, 0); 2048];
        code.nlocals = 65_536;
        code.framesize = code.nlocals;
        assert!(js_local_sets(&code, &[]).is_none());
    }

    #[test]
    fn live_sets_report_loop_headers_with_their_rows() {
        let mut code = unit(
            1,
            3,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::ad(Op::MOVE, 0, 2),
                // Back to pc 1: the displacement is relative to the next instruction.
                Ins::ad(Op::JMP, 0, (-3_i16).cast_unsigned()),
            ],
        );
        code.loops.push(1);
        let sets = live_sets(&code).expect("valid code");
        assert_eq!(sets.loop_headers(), &[(1, 1)]);
        assert_eq!(sets.registers(2).collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(sets.registers(1).collect::<Vec<_>>(), vec![0]);
    }

    /// Whether some path from instruction `start` reads `reg` before an edge writes it: the
    /// definition of membership in the solved row, searched register by register.
    fn read_ahead(graph: &super::Graph, start: usize, reg: u32) -> bool {
        let covers = |ranges: super::Ranges| ranges.iter().any(|(lo, hi)| (lo..hi).contains(&reg));
        let mut seen = vec![false; graph.effects.len()];
        seen[start] = true;
        let mut pending = vec![start];
        while let Some(index) = pending.pop() {
            if covers(graph.effects[index].reads) {
                return true;
            }
            for &edge in graph.edges(index) {
                if !covers(graph.written(index, edge)) && !core::mem::replace(&mut seen[edge.to], true) {
                    pending.push(edge.to);
                }
            }
        }
        false
    }

    #[test]
    fn solved_rows_match_a_path_search_through_loops_handlers_and_delegation() {
        let wide = vec!["x, y"; 40].join(", ");
        let source = format!(
            "def loops(d, n):\n    t = 0\n    for k, v in d.items():\n        while n:\n            n -= 1\n            if v: continue\n            if k: break\n        else:\n            t += 1\n        t += len([{wide}, k, v])\n    return t\n\
             def handlers(a):\n    for x in a:\n        try:\n            with x as y:\n                g(y, [x, y])\n        except E as e:\n            h(e)\n            continue\n        finally:\n            z(x)\n    return {{k: [v for v in a if v] for k in a}}\n\
             def delegate(a):\n    r = yield from a\n    for y in a:\n        yield y, r\n\
             async def waits(a):\n    async for y in a:\n        await y\n    async with a as b:\n        return b\n"
        );
        let mut ast = frontend::parse::parse(&source, frontend::ast::Mode::Module).expect("source parses");
        let symbols = frontend::symtable::build(&mut ast).expect("symbol table builds");
        let module = crate::compile(&ast, &symbols, "live.py").expect("source compiles");
        let mut units = vec![&module];
        let mut wide_rows = false;
        while let Some(code) = units.pop() {
            units.extend(&code.children);
            let instructions = crate::decode::decode(&code.code).expect("decodes");
            let graph = super::Graph::new(code, &instructions).expect("a graph");
            let sets = live_sets(code).expect("valid code");
            wide_rows |= code.framesize - code.nlocals > 64;
            for (index, ins) in instructions.iter().enumerate() {
                for reg in code.nlocals..code.framesize {
                    assert_eq!(
                        sets.contains(index, reg),
                        read_ahead(&graph, index, reg),
                        "{}: r{reg} at pc {}",
                        code.name,
                        ins.pc
                    );
                }
            }
        }
        assert!(wide_rows, "some unit has rows of more than one word");
    }

    #[test]
    fn hybrid_solver_matches_path_search_across_crossover_sparse_loops_and_handlers() {
        let assert_oracle = |label: &str, code: &CodeUnit| {
            let instructions = crate::decode::decode(&code.code).expect("decodes");
            let graph = super::Graph::new(code, &instructions).expect("a graph");
            let sets = live_sets(code).expect("valid code");
            for (index, ins) in instructions.iter().enumerate() {
                for reg in code.nlocals..code.framesize {
                    assert_eq!(
                        sets.contains(index, reg),
                        read_ahead(&graph, index, reg),
                        "{label}: r{reg} at pc {}",
                        ins.pc
                    );
                }
            }
        };
        let jump_to = |op: Op, reg: u8, from: usize, to: usize| {
            let disp = i16::try_from(to as isize - (from as isize + 1)).expect("short jump");
            Ins::aj(op, reg, disp)
        };

        // 1. Acyclic wide graph (> 512 rows, 4 bitset words, forward branches and handler).
        {
            let mut words = vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 1, 0),
                Ins::ad(Op::LOAD_NONE, 66, 0),
                Ins::ad(Op::LOAD_NONE, 131, 0),
                Ins::ad(Op::LOAD_NONE, 196, 0),
            ];
            let branch_at = words.len();
            words.push(Ins::ad(Op::NOP, 0, 0)); // patched to forward BR_FALSE
            for i in 0..540_u32 {
                let reg = (10 + (i % 180)) as u8;
                words.push(Ins::ad(Op::LOAD_NONE, reg, 0));
            }
            let merge = words.len();
            words[branch_at] = jump_to(Op::BR_FALSE, 0, branch_at, merge);
            words.push(Ins::ad(Op::MOVE, 0, 1));
            words.push(Ins::ad(Op::MOVE, 0, 66));
            words.push(Ins::ad(Op::MOVE, 0, 131));
            words.push(Ins::ad(Op::MOVE, 0, 196));
            words.push(Ins::ad(Op::RETURN_NONE, 0, 0));
            let handler = words.len() as u32;
            words.push(Ins::ad(Op::EXC_ENTER, 197, 198));
            words.push(Ins::ad(Op::MOVE, 0, 131));
            words.push(Ins::ad(Op::RERAISE, 198, 0));
            let mut code = unit(1, 200, words);
            code.exceptions.push(ExceptionEntry {
                start: 10,
                end: 500,
                target: handler,
                exc_dst: 198,
            });
            assert_oracle("acyclic_wide", &code);
        }

        // 2. Both sides of SWEEP_ROWS (512): active == 512 (sweep) and active == 513 & 650 (worklist),
        // with sparse loops, a self-loop, trailing acyclic code, and both forward & backward handlers.
        for &(back_at, label) in &[
            (511_usize, "at_crossover_512"),
            (512_usize, "above_crossover_513"),
            (649_usize, "worklist_sparse_650"),
        ] {
            let mut words = vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 1, 0),
                Ins::ad(Op::LOAD_NONE, 66, 0),
                Ins::ad(Op::LOAD_NONE, 131, 0),
                Ins::ad(Op::LOAD_NONE, 195, 0),
                // Skip over an early backward exception handler so it is reachable only via exc edge.
                jump_to(Op::JMP, 0, 5, 9),
            ];
            let early_handler = words.len() as u32; // pc 6
            words.push(Ins::ad(Op::EXC_ENTER, 197, 198));
            words.push(Ins::ad(Op::MOVE, 0, 66));
            words.push(Ins::ad(Op::RERAISE, 198, 0));
            // Small early loop (pc 9..=12) reading r1 and rewriting r2.
            let loop1 = words.len();
            words.push(Ins::ad(Op::MOVE, 0, 1));
            words.push(Ins::ad(Op::LOAD_NONE, 2, 0));
            words.push(Ins::ad(Op::MOVE, 0, 2));
            let j1 = words.len();
            words.push(jump_to(Op::BR_FALSE, 0, j1, loop1));
            // 1-instruction self-loop.
            let self_loop = words.len();
            words.push(jump_to(Op::BR_FALSE, 0, self_loop, self_loop));
            // Straight filler up to the trailing sparse loop ending at `back_at`.
            while words.len() + 4 < back_at {
                let reg = (20 + (words.len() % 150)) as u8;
                words.push(Ins::ad(Op::LOAD_NONE, reg, 0));
            }
            let loop2 = words.len();
            words.push(Ins::ad(Op::MOVE, 0, 131));
            words.push(Ins::ad(Op::LOAD_NONE, 131, 0));
            words.push(Ins::ad(Op::MOVE, 0, 195));
            while words.len() < back_at {
                words.push(Ins::ad(Op::NOP, 0, 0));
            }
            let j2 = words.len();
            debug_assert_eq!(j2, back_at);
            words.push(jump_to(Op::BR_FALSE, 0, j2, loop2));
            // Trailing acyclic rows past `last_back` reading r195.
            words.push(Ins::ad(Op::MOVE, 0, 195));
            words.push(Ins::ad(Op::LOAD_NONE, 196, 0));
            words.push(Ins::ad(Op::MOVE, 0, 196));
            words.push(Ins::ad(Op::RETURN_NONE, 0, 0));
            let late_handler = words.len() as u32;
            words.push(Ins::ad(Op::EXC_ENTER, 197, 199));
            words.push(Ins::ad(Op::MOVE, 0, 1));
            words.push(Ins::ad(Op::RERAISE, 199, 0));
            let mut code = unit(1, 200, words);
            // Backward exception edge (from mid-function back to pc 6) and forward exception edge.
            code.exceptions.push(ExceptionEntry {
                start: 30,
                end: 60,
                target: early_handler,
                exc_dst: 198,
            });
            code.exceptions.push(ExceptionEntry {
                start: loop2 as u32,
                end: (j2 + 1) as u32,
                target: late_handler,
                exc_dst: 199,
            });
            assert_oracle(label, &code);
        }
    }
}
