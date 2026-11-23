//! AArch64 disassembly using Arm's generated encoding and preferred-alias tables.
//!
//! Listings use lowercase assembler syntax, decimal immediates (except bitmasks), and
//! signed byte displacements for PC-relative operands. Arm's preferred aliases need
//! not be the ones LLVM prints for the same encoding.

use std::fmt::Write as _;

use decoderant_a64::{
    Code, DecoderOptions, Formatter, FormatterOptions, FormatterOutput, FormatterTextKind,
    Mnemonic, decode_word,
};

use crate::{Decoded, Text};

/// The architectural formatter prints absolute labels. Keep the listing relocatable
/// while retaining the absolute address separately for resolving symbols and exits.
struct Listing<'a> {
    text: &'a mut Text,
    displacement: i64,
}

impl FormatterOutput for Listing<'_> {
    fn write(&mut self, token: &str, kind: FormatterTextKind) {
        let result = match kind {
            FormatterTextKind::Label => write!(self.text, "#{}", self.displacement),
            // Match the condition-code synonyms used by the system assembler.
            FormatterTextKind::Mnemonic | FormatterTextKind::Keyword => {
                self.text.write_str(match token {
                    "cs" => "hs",
                    "cc" => "lo",
                    other => other,
                })
            }
            _ => self.text.write_str(token),
        };
        result.expect("instruction fits in disassembly text");
    }
}

/// MOV of a bitmask with just one nonzero (or one non-ones) halfword is ambiguous:
/// an assembler can choose MOVZ/MOVN instead of ORR. Spell out ORR in that case.
fn overlaps_move_wide(mask: u64, register_mask: u64) -> bool {
    let single_halfword = |n: u64| n.leading_zeros() / 16 + n.trailing_zeros() / 16 >= 3;
    single_halfword(mask) || single_halfword(!mask & register_mask)
}

/// Decodes the operands at `pc` without formatting. Reserved words have [`Code::Invalid`].
pub fn instruction(word: u32, pc: u64) -> decoderant_a64::Instruction {
    decode_word(word, pc, &DecoderOptions::default())
}

/// Decodes `word` at address `pc`. Reserved encodings remain visible as data.
pub fn decode(word: u32, pc: u64) -> Decoded {
    let instruction = instruction(word, pc);
    let mut text = Text::new();
    let target = if instruction.is_invalid() {
        write!(text, ".word 0x{word:08x}").expect("word fits in disassembly text");
        None
    } else {
        let target = instruction.label_target();
        let displacement = target.map_or(0, |target| {
            let base = if instruction.mnemonic() == Mnemonic::Adrp {
                pc & !0xfff
            } else {
                pc
            };
            target.wrapping_sub(base).cast_signed()
        });
        let preferred_aliases = match instruction.code() {
            code @ (Code::Orr_32_log_imm | Code::Orr_64_log_imm)
                if instruction.op_register(1).is_zero() =>
            {
                let mask = if code == Code::Orr_32_log_imm {
                    u64::from(u32::MAX)
                } else {
                    u64::MAX
                };
                !overlaps_move_wide(instruction.immediate(2), mask)
            }
            _ => true,
        };
        Formatter::with_options(FormatterOptions {
            preferred_aliases,
            hex_immediates: false,
            ..FormatterOptions::default()
        })
        .format(
            &instruction,
            &mut Listing {
                text: &mut text,
                displacement,
            },
        );
        target
    };
    Decoded {
        len: 4,
        text,
        target,
    }
}
