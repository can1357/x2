//! Register liveness and the live-top table (codegen.md §1.3).
//!
//! The collector scans a frame only below the live top of its current instruction, so a
//! temporary that no later instruction reads stops keeping its object alive. Fixed slots
//! (`0 .. nlocals`) are always live; liveness is computed for the temporaries above them by
//! a backward may-analysis over the encoded code, its exception table and the implicit
//! edges of delegation loops. The verifier checks the table with a forward analysis over the
//! same [`Graph`].

use abi::{Access, Op, Role, Span};

use crate::code::{CodeUnit, Constant};
use crate::decode::{Instruction, decode};
use crate::opflags::{ASSERT_NO_MESSAGE, RAISE_CAUSE, RAISE_EXC, YIELD_DELEGATED};

/// Up to four half-open register ranges.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ranges {
    items: [(u32, u32); 4],
    len: usize,
}

impl Ranges {
    const fn push(&mut self, start: u32, end: u32) {
        if start < end {
            self.items[self.len] = (start, end);
            self.len += 1;
        }
    }

    const fn clear(&mut self) {
        self.len = 0;
    }

    /// The ranges, as `(first, end)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.items[..self.len].iter().copied()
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
pub fn effects(ins: &Instruction, consts: &[Constant]) -> Option<Effects> {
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
            let Some(Constant::Function(spec)) = consts.get(ins.value(2) as usize) else {
                return None;
            };
            let end = spec
                .base
                .checked_add(spec.inputs.len())?
                .checked_add(spec.cells)?;
            effects.reads.push(spec.base, end);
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
    /// Successors of each instruction: fall-through, jump, exception handler, delegation exit.
    pub edges: Vec<Vec<Edge>>,
}

impl Graph {
    /// The graph of `code`, decoded as `instructions`.
    ///
    /// `None` when an operand or edge does not fit: a register at or above `framesize`, a jump
    /// or handler target that is not an instruction start.
    pub fn new(code: &CodeUnit, instructions: &[Instruction]) -> Option<Self> {
        let index_of = |pc: i64| {
            let pc = u32::try_from(pc).ok()?;
            instructions.binary_search_by_key(&pc, |ins| ins.pc).ok()
        };
        let mut touched = Vec::with_capacity(instructions.len());
        let mut edges = Vec::with_capacity(instructions.len());
        for (index, ins) in instructions.iter().enumerate() {
            let effect = effects(ins, &code.consts)?;
            if effect.end() > code.framesize {
                return None;
            }
            touched.push(effect);
            let mut out = Vec::with_capacity(2);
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
            let covering = code
                .exceptions
                .partition_point(|entry| entry.end <= ins.pc);
            if let Some(entry) = code.exceptions.get(covering)
                && entry.start <= ins.pc
            {
                if entry.exc_dst >= code.framesize {
                    return None;
                }
                out.push(Edge {
                    to: index_of(i64::from(entry.target))?,
                    kill: Kill::Register(entry.exc_dst),
                });
            }
            edges.push(out);
        }
        Some(Self {
            effects: touched,
            edges,
        })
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
    pub fn new(code: &CodeUnit, rows: usize) -> Self {
        let words = code.framesize.saturating_sub(code.nlocals).div_ceil(64) as usize;
        Self {
            base: code.nlocals,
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

    /// Adds the temporaries of `start .. end` to `set`.
    pub fn insert(&self, set: &mut [u64], start: u32, end: u32) {
        for reg in start.max(self.base)..end {
            let bit = (reg - self.base) as usize;
            set[bit / 64] |= 1 << (bit % 64);
        }
    }

    /// Removes the temporaries of `start .. end` from `set` (`end` may lie beyond the frame).
    pub fn remove(&self, set: &mut [u64], start: u32, end: u32) {
        let end = end.min(self.base + set.len() as u32 * 64);
        for reg in start.max(self.base)..end {
            let bit = (reg - self.base) as usize;
            set[bit / 64] &= !(1 << (bit % 64));
        }
    }

    /// The first temporary of `start .. end` in `set`.
    pub fn first_in(&self, set: &[u64], start: u32, end: u32) -> Option<u32> {
        (start.max(self.base)..end).find(|&reg| {
            let bit = (reg - self.base) as usize;
            set[bit / 64] & (1 << (bit % 64)) != 0
        })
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
/// an operand or edge does not fit the frame (the verifier reports those).
pub fn live_tops(code: &CodeUnit) -> Option<Vec<u16>> {
    let instructions = decode(&code.code).ok()?;
    let graph = Graph::new(code, &instructions)?;
    let mut live = TempSets::new(code, instructions.len());
    let mut next = live.scratch();
    let mut successor = live.scratch();
    let mut changed = true;
    while changed {
        changed = false;
        for index in (0..instructions.len()).rev() {
            next.fill(0);
            for (start, end) in graph.effects[index].reads.iter() {
                live.insert(&mut next, start, end);
            }
            for &edge in &graph.edges[index] {
                successor.copy_from_slice(live.row(edge.to));
                for (start, end) in graph.written(index, edge).iter() {
                    live.remove(&mut successor, start, end);
                }
                for (word, bits) in next.iter_mut().zip(&successor) {
                    *word |= bits;
                }
            }
            if live.row(index) != next.as_slice() {
                live.row_mut(index).copy_from_slice(&next);
                changed = true;
            }
        }
    }
    let mut tops = vec![0; code.code.len()];
    for (index, ins) in instructions.iter().enumerate() {
        let top = live
            .top(live.row(index))
            .max(graph.effects[index].end())
            .max(code.nlocals);
        let top = u16::try_from(top).ok()?;
        tops[ins.pc as usize..ins.next as usize].fill(top);
    }
    Some(tops)
}

#[cfg(test)]
mod tests {
    use abi::{Ins, Op};

    use super::live_tops;
    use crate::code::{CodeFlags, CodeUnit, ExceptionEntry, Location, PositionEntry, Sites};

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
        assert_eq!(tops[2], 3, "LOAD_NONE r2 writes r2 while r1 is live for the handler");
        assert_eq!(tops[4], 4, "EXC_ENTER touches r3 and reads r2");
        assert_eq!(tops[6], 3, "RERAISE reads r2 only");
    }
}
