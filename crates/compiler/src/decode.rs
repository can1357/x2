//! Decoding of encoded code words into instructions with typed operand fields.
//!
//! The verifier decodes untrusted words and reports a [`DecodeError`]; the liveness analysis
//! decodes the emitter's own output. Both read operands through the opcode table's roles.

use core::hint::cold_path;

use abi::{Ins, Op, Operands, Role, Wide};

/// One decoded operand: its role in the opcode table and its value (sign-extended when the
/// role is signed).
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// What the operand means.
    pub role: Role,
    /// The operand value.
    pub value: i64,
}

impl Field {
    /// An absent field (the C of an AD instruction, a missing X word).
    pub const EMPTY: Self = Self {
        role: Role::Unused,
        value: 0,
    };

    const fn unsigned(role: Role, value: usize) -> Self {
        Self {
            role,
            value: value as i64,
        }
    }
}

/// One decoded instruction.
#[derive(Debug)]
pub struct Instruction {
    /// Word offset of its first word (the widening prefix, if any).
    pub pc: u32,
    /// Word offset of the next instruction.
    pub next: u32,
    /// The core opcode.
    pub op: Op,
    /// A, B or D, C (unused for AD) and X (unused when absent).
    pub fields: [Field; 4],
}

impl Instruction {
    /// Field `field` as an unsigned value.
    pub const fn value(&self, field: usize) -> u32 {
        self.fields[field].value as u32
    }

    /// The core count operand, which sizes `Count`, `Pairs` and call windows.
    pub fn count(&self) -> u64 {
        self.fields[..3]
            .iter()
            .find(|field| field.role == Role::Count)
            .map_or(0, |field| field.value as u64)
    }

    /// The jump target and displacement, when the instruction has a jump operand.
    pub fn jump(&self) -> Option<(i64, i64)> {
        self.fields
            .iter()
            .find(|field| field.role == Role::Jump)
            .map(|field| (i64::from(self.next) + field.value, field.value))
    }
}

/// The short unpack jump and continuation a projected await resumes past.
pub fn projected_resume(instructions: &[Instruction], index: usize) -> Option<usize> {
    let yield_ = instructions.get(index)?;
    if yield_.op != Op::YIELD || !matches!(
        yield_.value(2),
        crate::opflags::YIELD_JS_AWAIT_NEXT_ITEM | crate::opflags::YIELD_JS_AWAIT_CALL_ITEM
    ) {
        return None;
    }
    let jump = instructions.get(index + 1)?;
    (jump.op == Op::JMP && jump.next == jump.pc + 1 && index + 2 < instructions.len())
        .then_some(index + 2)
}

/// The internal yield a guarded method call can enter instead of its ordinary jump.
pub fn projected_call(instructions: &[Instruction], index: usize) -> Option<usize> {
    let call = instructions.get(index)?;
    let jump = instructions.get(index + 1)?;
    let marked = instructions.get(index + 2)?;
    if call.op != Op::CALL_METHOD || call.value(2) != 0 || jump.op != Op::JMP || jump.next != jump.pc + 1
        || marked.op != Op::YIELD || marked.value(2) != crate::opflags::YIELD_JS_AWAIT_CALL_ITEM
        || marked.value(0) != call.value(0)
    {
        return None;
    }
    let resume = projected_resume(instructions, index + 2)?;
    let ordinary_pc = u32::try_from(jump.jump()?.0).ok()?;
    if ordinary_pc < instructions[resume].pc {
        return None;
    }
    let ordinary = instructions.binary_search_by_key(&ordinary_pc, |ins| ins.pc).ok()?;
    let next = &instructions[ordinary];
    (next.op == Op::YIELD && next.value(2) == crate::opflags::YIELD_JS_AWAIT
        && next.value(0) == call.value(0)).then_some(index + 2)
}

/// Code words that do not decode, at word offset `pc` when known.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DecodeError {
    /// Offset of the instruction that failed to decode.
    pub pc: Option<u32>,
    /// What is wrong.
    pub detail: String,
}

impl DecodeError {
    fn at(pc: u32, detail: impl Into<String>) -> Self {
        Self {
            pc: Some(pc),
            detail: detail.into(),
        }
    }
}

/// Decodes every instruction of `code`, in order.
pub fn decode(code: &[Ins]) -> Result<Vec<Instruction>, DecodeError> {
    if u32::try_from(code.len()).is_err() {
        return Err(DecodeError {
            pc: None,
            detail: "code length exceeds the PC representation".into(),
        });
    }
    // Every instruction takes at least one word.
    let mut instructions = Vec::with_capacity(code.len());
    let mut offset = 0_usize;
    while offset < code.len() {
        let pc = offset as u32;
        let (core, wide, prefix) = Wide::split(&code[offset..])
            .ok_or_else(|| DecodeError::at(pc, "truncated widening prefix"))?;
        let op = core
            .op()
            .filter(|op| core.prefix_words() == 0 && !op.is_quickened())
            .ok_or_else(|| {
                cold_path();
                DecodeError::at(pc, format!("invalid core opcode 0x{:02x}", core.op_byte()))
            })?;
        offset += prefix + 1;
        let a = wide.map_or_else(|| core.a(), Wide::a);
        let info = op.info();
        let mut fields = [Field::EMPTY; 4];
        let c = wide.map_or_else(|| core.c(), Wide::c);
        match op.operands_for_c(c as u32) {
            Operands::Abc {
                a: ar,
                b: br,
                c: cr,
            } => {
                fields[0] = Field::unsigned(ar, a);
                fields[1] = Field::unsigned(br, wide.map_or_else(|| core.b(), Wide::b));
                fields[2] = Field::unsigned(cr, c);
            }
            Operands::Ad { a: ar, d: dr } => {
                fields[0] = Field::unsigned(ar, a);
                fields[1] = if dr.is_signed() {
                    Field {
                        role: dr,
                        value: wide.map_or_else(|| core.sd(), Wide::sd) as i64,
                    }
                } else {
                    Field::unsigned(dr, wide.map_or_else(|| core.d(), Wide::d))
                };
            }
        }
        if prefix == 2 {
            let fits_wide = |field: &Field| field.value <= i64::from(u16::MAX);
            let [_, b, c, _] = fields;
            if !matches!(info.operands, Operands::Abc { .. })
                || (fits_wide(&b) && fits_wide(&c))
                || !(fits_wide(&b) || b.role.is_table_index())
                || !(fits_wide(&c) || c.role.is_table_index())
            {
                return Err(DecodeError::at(pc, "WIDE32 must extend an ABC table index only"));
            }
        }
        if let Some(role) = info.x {
            let x = *code
                .get(offset)
                .ok_or_else(|| DecodeError::at(pc, format!("{} has no X word", op.name())))?;
            fields[3] = Field {
                role,
                value: if role.is_signed() {
                    x.x_displacement() as i64
                } else {
                    i64::from(x.bits())
                },
            };
            offset += 1;
        }
        instructions.push(Instruction {
            pc,
            next: offset as u32,
            op,
            fields,
        });
    }
    Ok(instructions)
}

/// What a loader lays out from a unit's instructions before it builds the unit's block:
/// [`step_sites`] of its verified words. The code cache stores it with each unit, so loading
/// a unit from a blob decodes nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepSites {
    /// Whether the code has `IADDVK` or `ISUBVK`, which the runtime may rewrite to their
    /// constant-one forms at the first run.
    pub unit_steps: bool,
    /// The first word of the first `JS_BINOP` with a numeric operator
    /// ([`crate::opflags::js_numeric_operator`]); 0 without one.
    pub binary_first: u32,
    /// One past the first word of the last such `JS_BINOP`; 0 without one. The runtime
    /// keeps one binary site per word of `binary_first .. binary_end`.
    pub binary_end: u32,
}

/// [`StepSites`] of the verified words `code` (of malformed words, of their decodable
/// prefix: the verifier rejects them anyway).
pub fn step_sites(code: &[Ins]) -> StepSites {
    let mut sites = StepSites::default();
    let mut first = None;
    let mut pc = 0;
    while pc < code.len() {
        let Some((core, _, prefix)) = Wide::split(&code[pc..]) else { break };
        let Some(op) = core.op() else { break };
        sites.unit_steps |= matches!(op, Op::IADDVK | Op::ISUBVK);
        if op == Op::JS_BINOP
            && code
                .get(pc + prefix + 1)
                .is_some_and(|x| crate::opflags::js_numeric_operator(x.bits()))
        {
            first.get_or_insert(pc as u32);
            sites.binary_end = pc as u32 + 1;
        }
        pc += prefix + op.words();
    }
    sites.binary_first = first.unwrap_or(0);
    sites
}

#[cfg(test)]
mod tests {
    use abi::{Ins, Op};

    use super::{StepSites, step_sites};
    use crate::opflags::{JS_OP_ADD, JS_OP_IN};

    #[test]
    fn step_sites_find_unit_steps_and_the_numeric_binary_span() {
        let mut code = vec![Ins::ad(Op::ENTER, 0, 0)];
        // A `JS_BINOP` without a number leaf (`in`) has no site, even before the first one.
        code.extend([Ins::abc(Op::JS_BINOP, 0, 0, 0), Ins::x(JS_OP_IN)]);
        code.extend([Ins::abc(Op::JS_BINOP, 0, 0, 0), Ins::x(JS_OP_ADD)]);
        code.extend(Ins::wide_abc(Op::IADDVK, 0, 0, 256));
        code.extend([Ins::abc(Op::JS_BINOP, 0, 0, 0), Ins::x(JS_OP_ADD)]);
        code.push(Ins::ad(Op::RETURN, 0, 0));
        // The prefixed `IADDVK` takes two words: the last binary site starts at word 7.
        assert_eq!(
            step_sites(&code),
            StepSites { unit_steps: true, binary_first: 3, binary_end: 8 }
        );
        let plain = [Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)];
        assert_eq!(step_sites(&plain), StepSites::default());
    }
}
