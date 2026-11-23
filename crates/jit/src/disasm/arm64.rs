//! `AArch64` disassembler for the forms [`crate::emit::arm64`] encodes.
//!
//! Covered: add/sub (immediate, shifted, extended), logical (bitmask immediate, shifted register), move wide, bitfield and
//! `extr`, conditional select/compare, data processing with one to three sources, integer and
//! `d`-register loads/stores (every addressing mode the emitter has, literal and pairs included),
//! `s`-register loads/stores (single register and literal), scalar double and single FP
//! arithmetic, compares, moves and conversions, the `NEON` `cnt`/`addv`/`umov`/`bsl` forms,
//! branches, `adr`/`adrp`, `nop` and `brk`.
//!
//! Text follows `llvm-mc --disassemble -triple=aarch64`, preferred aliases included (`mov`,
//! `cmp`, `lsl`, `cset`, …); any other word prints as `.word 0x........`.

use std::fmt;

use super::Decoded;
use crate::emit::arm64::{Width, decode_logical_imm};

/// Condition-code names, by encoding.
const COND: [&str; 16] = [
    "eq", "ne", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al", "nv",
];

/// A general register: number, 64-bit, and whether register 31 is `sp` (else the zero register).
struct G(u32, bool, bool);

impl fmt::Display for G {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.0, self.1, self.2) {
            (31, true, true) => f.write_str("sp"),
            (31, false, true) => f.write_str("wsp"),
            (31, true, false) => f.write_str("xzr"),
            (31, false, false) => f.write_str("wzr"),
            (n, true, _) => write!(f, "x{n}"),
            (n, false, _) => write!(f, "w{n}"),
        }
    }
}

/// A `d` register.
struct D(u32);

impl fmt::Display for D {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "d{}", self.0)
    }
}

/// An optional `, <shift> #<amount>` suffix of shifted-register operands (`lsl #0` omitted).
struct Shift(u32, u32);

impl fmt::Display for Shift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self(0, 0) => Ok(()),
            &Self(kind, amount) => {
                let name = ["lsl", "lsr", "asr", "ror"][kind as usize];
                write!(f, ", {name} #{amount}")
            }
        }
    }
}

/// A base-plus-immediate memory operand: 0 offset, 1 post-index, 2 offset, 3 pre-index.
struct Mem(u32, i64, u32);

impl fmt::Display for Mem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let base = G(self.0, true, true);
        match (self.2, self.1) {
            (1, off) => write!(f, "[{base}], #{off}"),
            (3, off) => write!(f, "[{base}, #{off}]!"),
            (_, 0) => write!(f, "[{base}]"),
            (_, off) => write!(f, "[{base}, #{off}]"),
        }
    }
}

/// A register-offset extension suffix: `, <name>[ #<amount>]`, nothing for an empty name.
struct Ext(&'static str, Option<u32>);

impl fmt::Display for Ext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self("", _) => Ok(()),
            Self(name, None) => write!(f, ", {name}"),
            Self(name, Some(amount)) => write!(f, ", {name} #{amount}"),
        }
    }
}

/// A scalar FP register: `d` when the flag is set, else `s`.
struct F(bool, u32);

impl fmt::Display for F {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", if self.0 { 'd' } else { 's' }, self.1)
    }
}

/// A transfer register of a load or store.
enum Rt {
    /// A general register.
    G(G),
    /// A `d` register.
    D(D),
    /// An `s` register.
    S(F),
}

impl fmt::Display for Rt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::G(reg) => reg.fmt(f),
            Self::D(reg) => reg.fmt(f),
            Self::S(reg) => reg.fmt(f),
        }
    }
}

/// The `len`-bit field of `word` starting at bit `lo`.
const fn field(word: u32, lo: u32, len: u32) -> u32 {
    (word >> lo) & ((1 << len) - 1)
}

/// The `len`-bit field at `lo`, sign-extended.
fn signed(word: u32, lo: u32, len: u32) -> i64 {
    let shift = 64 - len;
    (i64::from(field(word, lo, len)) << shift) >> shift
}

/// Decodes the instruction `word` at address `pc`.
pub fn decode(word: u32, pc: u64) -> Decoded {
    let (text, target) =
        decode_text(word, pc).unwrap_or_else(|| (format!(".word 0x{word:08x}"), None));
    Decoded {
        len: 4,
        text,
        target,
    }
}

/// `text` with no PC-relative target.
const fn plain(text: String) -> (String, Option<u64>) {
    (text, None)
}

/// Text `<head>#<off>` for a PC-relative operand reaching `base + off`.
fn relative(head: fmt::Arguments<'_>, off: i64, base: u64) -> (String, Option<u64>) {
    (format!("{head}#{off}"), Some(base.wrapping_add_signed(off)))
}

/// The text and PC-relative target of `w`, or `None` for a word outside the covered forms.
fn decode_text(w: u32, pc: u64) -> Option<(String, Option<u64>)> {
    let sf = w >> 31 == 1;
    let rd = field(w, 0, 5);
    let rn = field(w, 5, 5);
    let rm = field(w, 16, 5);
    Some(match w {
        0xd503_201f => plain("nop".into()),
        _ if w & 0xffe0_001f == 0xd420_0000 => match field(w, 5, 16) {
            0 => plain("brk #0".to_owned()),
            imm => plain(format!("brk #0x{imm:x}")),
        },
        _ if w & 0xff9f_fc1f == 0xd61f_0000 && field(w, 21, 2) < 3 => match field(w, 21, 2) {
            0 => plain(format!("br {}", G(rn, true, false))),
            1 => plain(format!("blr {}", G(rn, true, false))),
            _ if rn == 30 => plain("ret".into()),
            _ => plain(format!("ret {}", G(rn, true, false))),
        },
        _ if w & 0x7c00_0000 == 0x1400_0000 => {
            let name = if sf { "bl" } else { "b" };
            relative(format_args!("{name} "), signed(w, 0, 26) * 4, pc)
        }
        _ if w & 0xff00_0010 == 0x5400_0000 => {
            let cond = COND[field(w, 0, 4) as usize];
            relative(format_args!("b.{cond} "), signed(w, 5, 19) * 4, pc)
        }
        _ if w & 0x7e00_0000 == 0x3400_0000 => {
            let name = if field(w, 24, 1) == 1 { "cbnz" } else { "cbz" };
            relative(
                format_args!("{name} {}, ", G(rd, sf, false)),
                signed(w, 5, 19) * 4,
                pc,
            )
        }
        _ if w & 0x7e00_0000 == 0x3600_0000 => {
            let name = if field(w, 24, 1) == 1 { "tbnz" } else { "tbz" };
            let bit = field(w, 31, 1) << 5 | field(w, 19, 5);
            let reg = G(rd, sf, false);
            relative(
                format_args!("{name} {reg}, #{bit}, "),
                signed(w, 5, 14) * 4,
                pc,
            )
        }
        _ if w & 0x1f00_0000 == 0x1000_0000 => {
            let imm = signed(w, 5, 19) << 2 | i64::from(field(w, 29, 2));
            let reg = G(rd, true, false);
            if sf {
                relative(format_args!("adrp {reg}, "), imm << 12, pc & !0xfff)
            } else {
                relative(format_args!("adr {reg}, "), imm, pc)
            }
        }
        _ if w & 0x3b00_0000 == 0x1800_0000 => {
            let (name, reg) = match (field(w, 30, 2), field(w, 26, 1)) {
                (0, 0) => ("ldr", Rt::G(G(rd, false, false))),
                (1, 0) => ("ldr", Rt::G(G(rd, true, false))),
                (2, 0) => ("ldrsw", Rt::G(G(rd, true, false))),
                (1, 1) => ("ldr", Rt::D(D(rd))),
                (0, 1) => ("ldr", Rt::S(F(false, rd))),
                _ => return None,
            };
            relative(format_args!("{name} {reg}, "), signed(w, 5, 19) * 4, pc)
        }
        _ => {
            return imm_forms(w, sf, rd, rn)
                .or_else(|| bitfield(w, sf, rd, rn))
                .or_else(|| arith_reg(w, sf, rd, rn, rm))
                .or_else(|| other_reg(w, sf, rd, rn, rm))
                .or_else(|| memory(w, rd, rn, rm))
                .or_else(|| fp(w, sf, rd, rn, rm))
                .map(|text| (text, None));
        }
    })
}

/// Whether `value` is a `movz`/`movn` of one halfword (LLVM's `isAnyMOVWMovAlias`).
fn is_move_wide(value: u64, x: bool) -> bool {
    let mask = if x { u64::MAX } else { 0xffff_ffff };
    let movz = |v: u64, shift: u32| (v != 0 || shift == 0) && v & !(0xffff << shift) == 0;
    (0..if x { 4 } else { 2 }).any(|i| {
        let shift = i * 16;
        movz(value & mask, shift) || movz(!value & mask, shift)
    })
}

/// `value` read as a signed register of the given width.
const fn as_signed(value: u64, x: bool) -> i64 {
    if x {
        value.cast_signed()
    } else {
        (value << 32).cast_signed() >> 32
    }
}

/// Add/sub immediate, logical immediate and move wide.
fn imm_forms(w: u32, sf: bool, rd: u32, rn: u32) -> Option<String> {
    if w & 0x1f80_0000 == 0x1100_0000 {
        let (sub, set) = (field(w, 30, 1) == 1, field(w, 29, 1) == 1);
        let imm = field(w, 10, 12);
        let lsl = if field(w, 22, 1) == 1 {
            ", lsl #12"
        } else {
            ""
        };
        let src = G(rn, sf, true);
        if set && rd == 31 {
            let name = if sub { "cmp" } else { "cmn" };
            return Some(format!("{name} {src}, #{imm}{lsl}"));
        }
        if !sub && !set && imm == 0 && lsl.is_empty() && (rd == 31 || rn == 31) {
            return Some(format!("mov {}, {src}", G(rd, sf, true)));
        }
        let name = ["add", "adds", "sub", "subs"][field(w, 29, 2) as usize];
        return Some(format!("{name} {}, {src}, #{imm}{lsl}", G(rd, sf, !set)));
    }
    if w & 0x1f80_0000 == 0x1200_0000 {
        let width = if sf { Width::X } else { Width::W };
        let value = decode_logical_imm(field(w, 10, 13), width)?;
        let opc = field(w, 29, 2);
        let src = G(rn, sf, false);
        if opc == 3 && rd == 31 {
            return Some(format!("tst {src}, #0x{value:x}"));
        }
        let dst = G(rd, sf, opc != 3);
        if opc == 1 && rn == 31 && !is_move_wide(value, sf) {
            return Some(format!("mov {dst}, #{}", as_signed(value, sf)));
        }
        let name = ["and", "orr", "eor", "ands"][opc as usize];
        return Some(format!("{name} {dst}, {src}, #0x{value:x}"));
    }
    if w & 0x1f80_0000 == 0x1280_0000 {
        let (opc, hw, imm) = (field(w, 29, 2), field(w, 21, 2), field(w, 5, 16));
        if opc == 1 || (!sf && hw > 1) {
            return None;
        }
        let shift = hw * 16;
        let dst = G(rd, sf, false);
        let mask = if sf { u64::MAX } else { 0xffff_ffff };
        let value = match opc {
            0 => !(u64::from(imm) << shift) & mask,
            2 => u64::from(imm) << shift,
            _ => u64::MAX,
        };
        let movz = |v: u64| (v != 0 || shift == 0) && v & !(0xffff << shift) == 0;
        // A 32-bit `movn` of 0xffff stays `movn` (the ARM ARM's MOV-inverted preference).
        let alias = match opc {
            2 => movz(value),
            0 => !movz(value) && movz(!value & mask) && (sf || imm != 0xffff),
            _ => false,
        };
        if alias {
            return Some(format!("mov {dst}, #{}", as_signed(value, sf)));
        }
        let name = ["movn", "", "movz", "movk"][opc as usize];
        let lsl = Shift(0, shift);
        return Some(format!("{name} {dst}, #{imm}{lsl}"));
    }
    None
}

/// Bitfield moves (with their `sxt*`/`uxt*`/shift/`*fiz`/`*fx`/`bfi`/`bfxil` aliases) and
/// `extr` (`ror` alias).
fn bitfield(w: u32, sf: bool, rd: u32, rn: u32) -> Option<String> {
    let size = if sf { 64 } else { 32 };
    let (immr, imms) = (field(w, 16, 6), field(w, 10, 6));
    let wide = field(w, 22, 1) == 1;
    if w & 0x1f80_0000 == 0x1300_0000 && wide == sf && (sf || (immr < 32 && imms < 32)) {
        let (dst, src) = (G(rd, sf, false), G(rn, sf, false));
        let opc = field(w, 29, 2);
        return match opc {
            0 | 2 => {
                let signed = opc == 0;
                if immr == 0 && (imms == 7 || imms == 15 || (imms == 31 && sf)) && (signed || !sf) {
                    let name = match (signed, imms) {
                        (true, 7) => "sxtb",
                        (true, 15) => "sxth",
                        (true, _) => "sxtw",
                        (false, 7) => "uxtb",
                        (false, _) => "uxth",
                    };
                    return Some(format!("{name} {dst}, {}", G(rn, false, false)));
                }
                if imms == size - 1 {
                    let name = if signed { "asr" } else { "lsr" };
                    return Some(format!("{name} {dst}, {src}, #{immr}"));
                }
                if !signed && immr != 0 && imms + 1 == immr {
                    return Some(format!("lsl {dst}, {src}, #{}", size - 1 - imms));
                }
                let prefix = if signed { "sbf" } else { "ubf" };
                if immr > imms {
                    Some(format!(
                        "{prefix}iz {dst}, {src}, #{}, #{}",
                        size - immr,
                        imms + 1
                    ))
                } else {
                    Some(format!(
                        "{prefix}x {dst}, {src}, #{immr}, #{}",
                        imms - immr + 1
                    ))
                }
            }
            1 if immr > imms => Some(format!("bfi {dst}, {src}, #{}, #{}", size - immr, imms + 1)),
            1 => Some(format!("bfxil {dst}, {src}, #{immr}, #{}", imms - immr + 1)),
            _ => None,
        };
    }
    if w & 0x7fa0_0000 == 0x1380_0000 && wide == sf && (sf || imms < 32) {
        let rm = field(w, 16, 5);
        let (dst, src) = (G(rd, sf, false), G(rn, sf, false));
        if rn == rm {
            return Some(format!("ror {dst}, {src}, #{imms}"));
        }
        return Some(format!("extr {dst}, {src}, {}, #{imms}", G(rm, sf, false)));
    }
    None
}

/// Add/sub with a shifted or extended register, and logical with a shifted register.
fn arith_reg(w: u32, sf: bool, rd: u32, rn: u32, rm: u32) -> Option<String> {
    let (dst, src, src2) = (G(rd, sf, false), G(rn, sf, false), G(rm, sf, false));
    let (kind, amount) = (field(w, 22, 2), field(w, 10, 6));
    if w & 0x1f20_0000 == 0x0b00_0000 {
        if kind == 3 || (!sf && amount > 31) {
            return None;
        }
        let shift = Shift(kind, amount);
        let (sub, set) = (field(w, 30, 1) == 1, field(w, 29, 1) == 1);
        if set && rd == 31 {
            let name = if sub { "cmp" } else { "cmn" };
            return Some(format!("{name} {src}, {src2}{shift}"));
        }
        if sub && rn == 31 {
            let name = if set { "negs" } else { "neg" };
            return Some(format!("{name} {dst}, {src2}{shift}"));
        }
        let name = ["add", "adds", "sub", "subs"][field(w, 29, 2) as usize];
        return Some(format!("{name} {dst}, {src}, {src2}{shift}"));
    }
    if w & 0x1f20_0000 == 0x0b20_0000 {
        let (option, imm3) = (field(w, 13, 3), field(w, 10, 3));
        if kind != 0 || imm3 > 4 {
            return None;
        }
        let set = field(w, 29, 1) == 1;
        let (dst, src) = (G(rd, sf, !set), G(rn, sf, true));
        let src2 = G(rm, option & 3 == 3, false);
        let extend = [
            "uxtb", "uxth", "uxtw", "uxtx", "sxtb", "sxth", "sxtw", "sxtx",
        ][option as usize];
        let lsl = ((rd == 31 && !set) || rn == 31) && option == if sf { 3 } else { 2 };
        let ext = match (lsl, imm3) {
            (true, 0) => Ext("", None),
            (true, n) => Ext("lsl", Some(n)),
            (false, 0) => Ext(extend, None),
            (false, n) => Ext(extend, Some(n)),
        };
        if set && rd == 31 {
            let name = if field(w, 30, 1) == 1 { "cmp" } else { "cmn" };
            return Some(format!("{name} {src}, {src2}{ext}"));
        }
        let name = ["add", "adds", "sub", "subs"][field(w, 29, 2) as usize];
        return Some(format!("{name} {dst}, {src}, {src2}{ext}"));
    }
    if w & 0x1f00_0000 == 0x0a00_0000 {
        if !sf && amount > 31 {
            return None;
        }
        let shift = Shift(kind, amount);
        let opc = field(w, 29, 2) << 1 | field(w, 21, 1);
        match opc {
            2 if rn == 31 && kind == 0 && amount == 0 => return Some(format!("mov {dst}, {src2}")),
            3 if rn == 31 => return Some(format!("mvn {dst}, {src2}{shift}")),
            6 if rd == 31 => return Some(format!("tst {src}, {src2}{shift}")),
            _ => {}
        }
        let name = ["and", "bic", "orr", "orn", "eor", "eon", "ands", "bics"][opc as usize];
        return Some(format!("{name} {dst}, {src}, {src2}{shift}"));
    }
    None
}

/// Data processing with one to three register sources, conditional select and compare.
fn other_reg(w: u32, sf: bool, rd: u32, rn: u32, rm: u32) -> Option<String> {
    let (dst, src, src2) = (G(rd, sf, false), G(rn, sf, false), G(rm, sf, false));
    if w & 0x7fe0_0000 == 0x1ac0_0000 {
        let name = match field(w, 10, 6) {
            2 => "udiv",
            3 => "sdiv",
            8 => "lsl",
            9 => "lsr",
            10 => "asr",
            11 => "ror",
            0x18 => "smax",
            0x1a => "smin",
            _ => return None,
        };
        return Some(format!("{name} {dst}, {src}, {src2}"));
    }
    if w & 0x5fff_0000 == 0x5ac0_0000 {
        let name = match (field(w, 10, 6), sf) {
            (0, _) => "rbit",
            (1, _) => "rev16",
            (2, false) | (3, true) => "rev",
            (2, true) => "rev32",
            (4, _) => "clz",
            (5, _) => "cls",
            _ => return None,
        };
        return Some(format!("{name} {dst}, {src}"));
    }
    if w & 0x7f00_0000 == 0x1b00_0000 {
        let (op31, o0, ra) = (field(w, 21, 3), field(w, 15, 1), field(w, 10, 5));
        let (name, alias, long) = match (op31, o0, sf) {
            (0, 0, _) => ("madd", "mul", false),
            (0, _, _) => ("msub", "mneg", false),
            (1, 0, true) => ("smaddl", "smull", true),
            (1, 1, true) => ("smsubl", "smnegl", true),
            (5, 0, true) => ("umaddl", "umull", true),
            (5, 1, true) => ("umsubl", "umnegl", true),
            (2, 0, true) if ra == 31 => return Some(format!("smulh {dst}, {src}, {src2}")),
            (6, 0, true) if ra == 31 => return Some(format!("umulh {dst}, {src}, {src2}")),
            _ => return None,
        };
        let (src, src2) = (G(rn, sf && !long, false), G(rm, sf && !long, false));
        if ra == 31 {
            return Some(format!("{alias} {dst}, {src}, {src2}"));
        }
        return Some(format!("{name} {dst}, {src}, {src2}, {}", G(ra, sf, false)));
    }
    let cond = field(w, 12, 4);
    if w & 0x3fe0_0800 == 0x1a80_0000 && field(w, 11, 1) == 0 {
        let op = field(w, 30, 1) << 1 | field(w, 10, 1);
        let inverted = COND[(cond ^ 1) as usize];
        if rn == rm && cond < 14 {
            match op {
                1 | 2 if rn == 31 => {
                    let name = if op == 1 { "cset" } else { "csetm" };
                    return Some(format!("{name} {dst}, {inverted}"));
                }
                1..=3 => {
                    let name = ["", "cinc", "cinv", "cneg"][op as usize];
                    return Some(format!("{name} {dst}, {src}, {inverted}"));
                }
                _ => {}
            }
        }
        let name = ["csel", "csinc", "csinv", "csneg"][op as usize];
        return Some(format!(
            "{name} {dst}, {src}, {src2}, {}",
            COND[cond as usize]
        ));
    }
    if w & 0x3fe0_0410 == 0x3a40_0000 {
        let name = if field(w, 30, 1) == 1 { "ccmp" } else { "ccmn" };
        let nzcv = field(w, 0, 4);
        let cond = COND[cond as usize];
        if field(w, 11, 1) == 1 {
            return Some(format!("{name} {src}, #{rm}, #{nzcv}, {cond}"));
        }
        return Some(format!("{name} {src}, {src2}, #{nzcv}, {cond}"));
    }
    None
}

/// Loads and stores: single register (unsigned offset, unscaled, pre/post-index, register
/// offset) and pairs.
fn memory(w: u32, rt: u32, rn: u32, rm: u32) -> Option<String> {
    let (size, fp) = (field(w, 30, 2), field(w, 26, 1) == 1);
    if w & 0x3a00_0000 == 0x2800_0000 {
        let (mode, load) = (field(w, 23, 2), field(w, 22, 1) == 1);
        let (name, x, scale) = match (size, fp, load) {
            (0, false, _) => (if load { "ldp" } else { "stp" }, false, 4),
            (1, false, true) => ("ldpsw", true, 4),
            (2, false, _) | (1, true, _) => (if load { "ldp" } else { "stp" }, true, 8),
            _ => return None,
        };
        if mode == 0 {
            return None;
        }
        let mem = Mem(rn, signed(w, 15, 7) * scale, mode);
        let rt2 = field(w, 10, 5);
        return Some(if fp {
            format!("{name} {}, {}, {mem}", D(rt), D(rt2))
        } else {
            format!("{name} {}, {}, {mem}", G(rt, x, false), G(rt2, x, false))
        });
    }
    let opc = field(w, 22, 2);
    let (suffix, reg) = match (size, fp, opc) {
        (_, true, _) if size < 2 || opc > 1 => return None,
        (2, true, _) => ("", Rt::S(F(false, rt))),
        (_, true, _) => ("", Rt::D(D(rt))),
        (3, false, 2..) | (2, false, 3) => return None,
        (_, false, _) => {
            let suffix = match (size, opc) {
                (0, 0 | 1) => "b",
                (1, 0 | 1) => "h",
                (0, _) => "sb",
                (1, _) => "sh",
                (2, 2) => "sw",
                _ => "",
            };
            let x = (size == 3) || (opc == 2);
            (suffix, Rt::G(G(rt, x, false)))
        }
    };
    let op = if opc == 0 { "st" } else { "ld" };
    if w & 0x3b00_0000 == 0x3900_0000 {
        let off = i64::from(field(w, 10, 12)) << size;
        return Some(format!("{op}r{suffix} {reg}, {}", Mem(rn, off, 2)));
    }
    if w & 0x3b20_0000 == 0x3800_0000 {
        let mode = field(w, 10, 2);
        let off = signed(w, 12, 9);
        return match mode {
            0 => Some(format!("{op}ur{suffix} {reg}, {}", Mem(rn, off, 2))),
            1 | 3 => Some(format!("{op}r{suffix} {reg}, {}", Mem(rn, off, mode))),
            _ => None,
        };
    }
    if w & 0x3b20_0c00 == 0x3820_0800 {
        let (option, shift) = (field(w, 13, 3), field(w, 12, 1) == 1);
        let extend = match option {
            2 => "uxtw",
            3 => "lsl",
            6 => "sxtw",
            7 => "sxtx",
            _ => return None,
        };
        let index = G(rm, option & 1 == 1, false);
        let base = G(rn, true, true);
        let ext = match (option, shift) {
            (3, false) => Ext("", None),
            (_, false) => Ext(extend, None),
            (_, true) => Ext(extend, Some(size)),
        };
        return Some(format!("{op}r{suffix} {reg}, [{base}, {index}{ext}]"));
    }
    None
}

/// Scalar FP: double and single arithmetic, compares, `fcsel`, `fmov` (register, to/from a
/// general register), `fcvt` between them, and integer conversions; double `fmov` immediate
/// and `movi d`; the `NEON` `cnt`/`addv`/`umov`/`bsl` forms used for `popcnt` and `copysign`.
fn fp(w: u32, sf: bool, rd: u32, rn: u32, rm: u32) -> Option<String> {
    // The two-lane forms of the paired IR operations.
    if w & 0xffff_fc00 == 0x6ee1_f800 {
        return Some(format!("fsqrt v{rd}.2d, v{rn}.2d"));
    }
    if w & 0xffe0_fc00 == 0x6e60_fc00 {
        return Some(format!("fdiv v{rd}.2d, v{rn}.2d, v{rm}.2d"));
    }
    if w & 0xffff_fc00 == 0x6e18_0400 {
        return Some(format!("mov v{rd}.d[1], v{rn}.d[0]"));
    }
    if w & 0xffff_fc00 == 0x5e18_0400 {
        return Some(format!("mov {}, v{rn}.d[1]", D(rd)));
    }
    if w & 0xffe0_8000 == 0x1f60_8000 {
        let ra = field(w, 10, 5);
        return Some(format!("fnmsub {}, {}, {}, {}", D(rd), D(rn), D(rm), D(ra)));
    }
    if w & 0xffff_fc00 == 0x0e20_5800 {
        return Some(format!("cnt v{rd}.8b, v{rn}.8b"));
    }
    if w & 0xffff_fc00 == 0x0e31_b800 {
        return Some(format!("addv b{rd}, v{rn}.8b"));
    }
    if w & 0xffff_fc00 == 0x0e01_3c00 {
        return Some(format!("umov {}, v{rn}.b[0]", G(rd, false, false)));
    }
    if w & 0xffe0_fc00 == 0x2e60_1c00 {
        return Some(format!("bsl v{rd}.8b, v{rn}.8b, v{rm}.8b"));
    }
    if w & 0xffff_fc00 == 0x1e22_c000 {
        return Some(format!("fcvt {}, {}", D(rd), F(false, rn)));
    }
    if w & 0xffff_fc00 == 0x1e62_4000 {
        return Some(format!("fcvt {}, {}", F(false, rd), D(rn)));
    }
    // Scalar `s` (type 00) and `d` (type 01) forms share encodings apart from bit 22.
    let dbl = field(w, 22, 1) == 1;
    let r = |n| F(dbl, n);
    let ws = w & !0x0040_0000;
    if ws & 0xffe0_0c00 == 0x1e20_0800 {
        let names = [
            "fmul", "fdiv", "fadd", "fsub", "fmax", "fmin", "fmaxnm", "fminnm", "fnmul",
        ];
        let name = names.get(field(w, 12, 4) as usize)?;
        return Some(format!("{name} {}, {}, {}", r(rd), r(rn), r(rm)));
    }
    if ws & 0xffe0_7c00 == 0x1e20_4000 {
        let name = match field(w, 15, 6) {
            0 => "fmov",
            1 => "fabs",
            2 => "fneg",
            3 => "fsqrt",
            8 => "frintn",
            9 => "frintp",
            10 => "frintm",
            11 => "frintz",
            12 => "frinta",
            14 => "frintx",
            15 => "frinti",
            _ => return None,
        };
        return Some(format!("{name} {}, {}", r(rd), r(rn)));
    }
    if ws & 0xffe0_fc07 == 0x1e20_2000 {
        let name = if field(w, 4, 1) == 1 { "fcmpe" } else { "fcmp" };
        if field(w, 3, 1) == 1 {
            return (rm == 0).then(|| format!("{name} {}, #0.0", r(rn)));
        }
        return Some(format!("{name} {}, {}", r(rn), r(rm)));
    }
    if ws & 0xffe0_0c00 == 0x1e20_0c00 {
        let cond = COND[field(w, 12, 4) as usize];
        return Some(format!("fcsel {}, {}, {}, {cond}", r(rd), r(rn), r(rm)));
    }
    if w & 0xffe0_1fe0 == 0x1e60_1000 {
        let imm8 = field(w, 13, 8);
        let exp = i32::try_from(field(imm8, 4, 3)).ok()?;
        let exp = if exp >= 4 { exp - 8 } else { exp } + 1;
        let magnitude = f64::from(16 + field(imm8, 0, 4)) / 16.0 * 2f64.powi(exp);
        let value = if imm8 >> 7 == 1 {
            -magnitude
        } else {
            magnitude
        };
        return Some(format!("fmov {}, #{value:.8}", D(rd)));
    }
    if w & 0xfff8_fc00 == 0x2f00_e400 {
        let abcdefgh = field(w, 16, 3) << 5 | field(w, 5, 5);
        let value = (0..8)
            .filter(|bit| abcdefgh >> bit & 1 == 1)
            .fold(0u64, |v, bit| v | 0xff << (bit * 8));
        if value == 0 {
            return Some(format!("movi {}, #0000000000000000", D(rd)));
        }
        // LLVM's `#%#016llx`: the width counts the `0x`.
        return Some(format!("movi {}, #{value:#016x}", D(rd)));
    }
    if w & 0x7ffe_0000 == 0x1e42_0000 {
        let fbits = 64 - field(w, 10, 6);
        let name = if field(w, 16, 1) == 0 {
            "scvtf"
        } else {
            "ucvtf"
        };
        return (sf || fbits <= 32)
            .then(|| format!("{name} {}, {}, #{fbits}", D(rd), G(rn, sf, false)));
    }
    if ws & 0x7fe0_fc00 == 0x1e20_0000 {
        let gpr = |n| G(n, sf, false);
        let name = match field(w, 16, 5) {
            0b00_010 => return Some(format!("scvtf {}, {}", r(rd), gpr(rn))),
            0b00_011 => return Some(format!("ucvtf {}, {}", r(rd), gpr(rn))),
            0b00_110 if sf == dbl => return Some(format!("fmov {}, {}", gpr(rd), r(rn))),
            0b00_111 if sf == dbl => return Some(format!("fmov {}, {}", r(rd), gpr(rn))),
            0b00_000 => "fcvtns",
            0b00_001 => "fcvtnu",
            0b00_100 => "fcvtas",
            0b00_101 => "fcvtau",
            0b01_000 => "fcvtps",
            0b01_001 => "fcvtpu",
            0b10_000 => "fcvtms",
            0b10_001 => "fcvtmu",
            0b11_000 => "fcvtzs",
            0b11_001 => "fcvtzu",
            _ => return None,
        };
        return Some(format!("{name} {}, {}", gpr(rd), r(rn)));
    }
    None
}
