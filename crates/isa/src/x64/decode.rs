//! x86-64 disassembly. Zydis decodes from static ISA tables into a fixed-size operand array;
//! the listing uses LLVM's Intel spellings, decimal immediates and relative branch offsets.

use core::fmt::{self, Write as _};
use std::sync::LazyLock;

use zydis::ffi::{DecodedOperand, DecodedOperandKind, MemoryInfo, RawInfoKindSpecific};
use zydis::{
    Decoder, DecoderMode, Formatter, InstructionAttributes as Attr, InstructionCategory,
    InstructionEncoding, Mnemonic, OpcodeMap, OperandEncoding, OutputBuffer, Register,
    RegisterClass, VisibleOperands,
};

use crate::{Decoded, Text};

/// A decoded x86 instruction with its visible operands stored inline.
pub type Instruction = zydis::Instruction<VisibleOperands>;
static DECODER: LazyLock<Decoder> = LazyLock::new(|| {
    let mut decoder = Decoder::new64();
    // This ISA profile has no Intel MPX: 0F 1A/1B are the architected reserved NOPs,
    // not MPX instructions with restricted BND register fields.
    decoder
        .enable_mode(DecoderMode::MPX, false)
        .expect("valid decoder mode");
    decoder
});

/// Decodes one instruction and its operands without formatting. Invalid or truncated input returns `None`.
pub fn instruction(code: &[u8]) -> Option<Instruction> {
    DECODER.decode_first::<VisibleOperands>(code).ok().flatten()
}

/// Decodes the first instruction of the nonempty `code` slice at `pc`.
pub fn decode(code: &[u8], pc: u64) -> Decoded {
    let Some(insn) = instruction(code) else {
        return Decoded::byte(code[0]);
    };
    let mut result = Decoded {
        len: usize::from(insn.length),
        text: Text::new(),
        target: relative_target(&insn, pc),
    };
    format_instruction(&insn, code, &mut result.text).expect("bounded x86 instruction text");
    result
}

/// Resolves a direct branch or IP-relative memory operand at `pc` without rendering it.
pub fn relative_target(insn: &Instruction, pc: u64) -> Option<u64> {
    let next = pc.wrapping_add(u64::from(insn.length));
    insn.operands()
        .iter()
        .find_map(|operand| match &operand.kind {
            DecodedOperandKind::Mem(mem) => ip_target(mem, next),
            DecodedOperandKind::Imm(imm) if imm.is_relative => {
                Some(next.wrapping_add_signed(imm.value.cast_signed()))
            }
            _ => None,
        })
}

fn ip_target(mem: &MemoryInfo, next: u64) -> Option<u64> {
    match mem.base {
        Register::RIP => Some(next.wrapping_add_signed(mem.disp.displacement)),
        Register::EIP => Some(u64::from(
            (next as u32).wrapping_add(mem.disp.displacement as u32),
        )),
        _ => None,
    }
}

/// Zydis uses the negated condition-code spelling in its ISA tables.
fn mnemonic(insn: &Instruction) -> &'static str {
    use Mnemonic as M;
    match insn.mnemonic {
        M::JZ => "je",
        M::JNZ => "jne",
        M::JNB => "jae",
        M::JNBE => "ja",
        M::JNL => "jge",
        M::JNLE => "jg",
        M::CMOVZ => "cmove",
        M::CMOVNZ => "cmovne",
        M::CMOVNB => "cmovae",
        M::CMOVNBE => "cmova",
        M::CMOVNL => "cmovge",
        M::CMOVNLE => "cmovg",
        M::SETZ => "sete",
        M::SETNZ => "setne",
        M::SETNB => "setae",
        M::SETNBE => "seta",
        M::SETNL => "setge",
        M::SETNLE => "setg",
        M::MOV
            if insn.raw.imm[0].size == 64
                || matches!(insn.opcode, 0xa0..=0xa3) && insn.address_width == 64 =>
        {
            "movabs"
        }
        M::SYSRET if insn.operand_width == 64 => "sysretq",
        M::SYSEXIT if insn.operand_width == 64 => "sysexitq",
        // The q suffix distinguishes the implicit RAX/RDX lengths from EAX/EDX.
        M::PCMPESTRM | M::PCMPESTRI | M::VPCMPESTRM | M::VPCMPESTRI
            if match &insn.raw.kind_specific {
                RawInfoKindSpecific::Legacy(rex) => rex.W != 0,
                RawInfoKindSpecific::Vex(vex) => vex.W != 0,
                _ => false,
            } =>
        {
            match insn.mnemonic {
                M::PCMPESTRM => "pcmpestrmq",
                M::PCMPESTRI => "pcmpestriq",
                M::VPCMPESTRM => "vpcmpestrmq",
                _ => "vpcmpestriq",
            }
        }
        m => m.static_string().expect("decoded mnemonic"),
    }
}

fn prefixes(out: &mut Text, insn: &Instruction) -> fmt::Result {
    let flags = insn.attributes;
    // String instructions have no visible operands; retain qualifiers that change their
    // implicit address registers or source segment.
    if matches!(
        insn.meta.category,
        InstructionCategory::STRINGOP | InstructionCategory::IOSTRINGOP
    ) {
        if insn.address_width == 32 {
            out.write_str("addr32 ")?;
        }
        if flags.contains(Attr::HAS_SEGMENT_FS) {
            out.write_str("fs ")?;
        }
        if flags.contains(Attr::HAS_SEGMENT_GS) {
            out.write_str("gs ")?;
        }
    }
    if !flags.intersects(
        Attr::HAS_XACQUIRE
            | Attr::HAS_XRELEASE
            | Attr::HAS_LOCK
            | Attr::HAS_REP
            | Attr::HAS_REPE
            | Attr::HAS_REPNE
            | Attr::HAS_NOTRACK
            | Attr::HAS_BND,
    ) {
        return Ok(());
    }
    for (flag, text) in [
        (Attr::HAS_XACQUIRE, "xacquire "),
        (Attr::HAS_XRELEASE, "xrelease "),
        (Attr::HAS_LOCK, "lock "),
        (Attr::HAS_REP, "rep "),
        (Attr::HAS_REPE, "repe "),
        (Attr::HAS_REPNE, "repne "),
        (Attr::HAS_NOTRACK, "notrack "),
        (Attr::HAS_BND, "bnd "),
    ] {
        if flags.contains(flag) {
            out.write_str(text)?;
        }
    }
    Ok(())
}

fn format_instruction(insn: &Instruction, code: &[u8], out: &mut Text) -> fmt::Result {
    let operands = insn.operands();
    if matches!(
        insn.encoding,
        InstructionEncoding::EVEX | InstructionEncoding::MVEX
    ) {
        // The native formatter owns AVX-512 mask, broadcast, swizzle and rounding decorations.
        let mut bytes = [0; 256];
        let mut buf = OutputBuffer::new(&mut bytes);
        Formatter::intel()
            .format_ex(None, insn, &mut buf, None)
            .expect("bounded vector instruction");
        return out.write_str(buf.as_str().expect("ASCII instruction"));
    }
    prefixes(out, insn)?;
    out.write_str(mnemonic(insn))?;
    // LLVM puts the accumulator first for 90+r, and the ModRM.reg operand first for register
    // exchanges. Memory exchanges retain the encoded r/m,reg order.
    let reverse = insn.mnemonic == Mnemonic::XCHG
        && operands.len() == 2
        && match operands[0].kind {
            DecodedOperandKind::Reg(reg) if (0x90..=0x97).contains(&insn.opcode) => {
                !matches!(reg, Register::AX | Register::EAX | Register::RAX)
            }
            DecodedOperandKind::Reg(_)
                if matches!(operands[1].kind, DecodedOperandKind::Reg(_)) =>
            {
                operands[0].encoding != OperandEncoding::MODRM_REG
            }
            _ => false,
        };
    let implicit_count =
        insn.opcode_map == OpcodeMap::DEFAULT && matches!(insn.opcode, 0xd0 | 0xd1);
    // 0F 1F /0 is the ordinary one-operand alignment NOP. Other reserved NOP forms
    // can have a second register operand and must not be truncated to this spelling.
    let align_nop = insn.mnemonic == Mnemonic::NOP
        && insn.opcode_map == OpcodeMap::_0F
        && insn.opcode == 0x1f
        && code[usize::from(insn.raw.prefix_count) + 2] & 0x38 == 0;
    for i in 0..if implicit_count || align_nop {
        1
    } else {
        operands.len()
    } {
        out.write_str(if i == 0 { " " } else { ", " })?;
        let operand = &operands[if reverse { 1 - i } else { i }];
        match &operand.kind {
            DecodedOperandKind::Reg(reg) => {
                let reg = match insn.mnemonic {
                    Mnemonic::LAR | Mnemonic::LSL if i == 1 => {
                        RegisterClass::GPR16.encode(reg.id())
                    }
                    Mnemonic::MOVMSKPS
                    | Mnemonic::MOVMSKPD
                    | Mnemonic::PMOVMSKB
                    | Mnemonic::VMOVMSKPS
                    | Mnemonic::VMOVMSKPD
                    | Mnemonic::VPMOVMSKB
                        if i == 0 =>
                    {
                        RegisterClass::GPR32.encode(reg.id())
                    }
                    _ => *reg,
                };
                out.write_str(reg.static_string().expect("decoded register"))?;
            }
            DecodedOperandKind::Mem(mem) => {
                memory(out, insn, operand, mem)?;
            }
            DecodedOperandKind::Imm(imm) if imm.is_relative => {
                let disp = imm.value.cast_signed();
                write!(out, "{disp}")?;
            }
            DecodedOperandKind::Imm(imm) => immediate(out, insn, imm.value, operand.size)?,
            DecodedOperandKind::Ptr(ptr) => write!(out, "{}:{}", ptr.segment, ptr.offset)?,
            DecodedOperandKind::Unused => unreachable!("visible operand"),
        }
    }
    if matches!(
        insn.mnemonic,
        Mnemonic::BLENDVPS | Mnemonic::BLENDVPD | Mnemonic::PBLENDVB
    ) {
        out.write_str(", xmm0")?;
    }
    Ok(())
}

fn immediate(out: &mut Text, insn: &Instruction, value: u64, bits: u16) -> fmt::Result {
    // LLVM listings use decimal unsigned byte/word literals (including shuffle controls), but
    // signed imm32 and sign-extended push, multiply and ALU literals. A MOV register immediate
    // carries its full unsigned value.
    if insn.opcode_map == OpcodeMap::DEFAULT {
        let size = insn.raw.imm[0].size;
        if matches!(insn.opcode, 0x6a | 0x6b | 0x83) {
            return write!(out, "{}", value as i8);
        }
        if size == 32 && !matches!(insn.opcode, 0xb8..=0xbf) {
            return write!(out, "{}", value as i32);
        }
    }
    match bits {
        8 => write!(out, "{}", value as u8),
        16 => write!(out, "{}", value as u16),
        32 => write!(out, "{}", value as u32),
        _ => write!(out, "{value}"),
    }
}

fn memory(
    out: &mut Text,
    insn: &Instruction,
    operand: &DecodedOperand,
    mem: &MemoryInfo,
) -> fmt::Result {
    if insn.mnemonic != Mnemonic::LEA {
        // CLFLUSH invalidates a cache line, but its encoded memory operand is m8.
        let bits = if insn.mnemonic == Mnemonic::CLFLUSH {
            8
        } else {
            operand.size
        };
        out.write_str(match bits {
            8 => "byte ptr ",
            16 => "word ptr ",
            32 => "dword ptr ",
            48 => "fword ptr ",
            64 => "qword ptr ",
            80 => "tbyte ptr ",
            128 => "xmmword ptr ",
            256 => "ymmword ptr ",
            512 => "zmmword ptr ",
            _ => "",
        })?;
    }
    // In long mode only FS/GS affect address calculation. Keep explicit ignored overrides as
    // well, particularly CS in the standard 10-byte alignment NOP (LLVM prints it).
    if insn.attributes.contains(Attr::HAS_SEGMENT_FS) {
        out.write_str("fs:")?;
    } else if insn.attributes.contains(Attr::HAS_SEGMENT_GS) {
        out.write_str("gs:")?;
    } else if !insn.attributes.contains(Attr::HAS_NOTRACK) {
        let prefix = insn.raw.prefixes[..usize::from(insn.raw.prefix_count)]
            .iter()
            .rev()
            .find_map(|p| match p.value {
                0x26 => Some("es:"),
                0x2e => Some("cs:"),
                0x36 => Some("ss:"),
                0x3e => Some("ds:"),
                _ => None,
            });
        if let Some(prefix) = prefix {
            out.write_str(prefix)?;
        }
    }
    out.write_char('[')?;
    let base = mem.base != Register::NONE;
    let index = mem.index != Register::NONE;
    if base {
        out.write_str(mem.base.static_string().expect("memory base"))?;
    }
    if index {
        if base {
            out.write_str(" + ")?;
        }
        if mem.scale > 1 {
            write!(out, "{}*", mem.scale)?;
        }
        out.write_str(mem.index.static_string().expect("memory index"))?;
    }
    let disp = mem.disp.displacement;
    if !base && !index {
        write!(out, "{disp}")?;
    } else if disp < 0 {
        write!(out, " - {}", disp.unsigned_abs())?;
    } else if disp > 0 {
        write!(out, " + {disp}")?;
    }
    out.write_char(']')
}
