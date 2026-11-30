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
