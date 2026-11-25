//! Long-mode form selection. The generated opcode maps contain either a form ID,
//! zero (unsupported), or a negative index into a shared decision tree. Most
//! instructions need only a prefix or ModRM field after the initial opcode lookup.

use super::Prefixes;

pub(super) const LOCK: u16 = 1 << 0;
pub(super) const REP: u16 = 1 << 1;
pub(super) const REPNE: u16 = 1 << 2;
pub(super) const XACQUIRE: u16 = 1 << 3;
pub(super) const XRELEASE: u16 = 1 << 4;
pub(super) const BND: u16 = 1 << 5;
pub(super) const NOTRACK: u16 = 1 << 6;
pub(super) const STRING: u16 = 1 << 7;

pub(super) struct Form {
    pub(super) mnemonic: &'static str,
    pub(super) args: &'static [Kind],
    pub(super) mem_bits: u16,
    pub(super) modrm: bool,
    pub(super) flags: u16,
}

#[derive(Copy, Clone)]
enum Field {
    Pp,
    Op16,
    Addr32,
    W,
    R,
    B,
    L,
    Vused,
    Mod,
    Reg,
    Rm,
}

macro_rules! forms {
    ($( $mnemonic:literal => [ $( ($args:literal, $bits:literal, $modrm:literal, $flags:expr) ),* $(,)? ] ),* $(,)?) => {
        &[ $( $( Form {
            mnemonic: $mnemonic, args: ARGS[$args], mem_bits: $bits, modrm: $modrm, flags: $flags,
        }, )* )* ]
    };
}

include!("data.rs");

pub(super) fn lookup(p: &Prefixes, map: u8, opcode: u8, next: Option<u8>) -> Option<&'static Form> {
    // The caller has parsed map 0..3 (legacy), or map 1..3 (VEX).
    let page = usize::from(map) + if p.vex { 3 } else { 0 };
    let mut id = OPCODES[page][usize::from(opcode)];
    while id < 0 {
        let (field, base) = NODES[usize::from(id.unsigned_abs()) - 1];
        let value = match field {
            Field::Pp => p.pp,
            Field::Op16 => u8::from(p.op16),
            Field::Addr32 => u8::from(p.addr32),
            Field::W => (p.rex >> 3) & 1,
            Field::R => (p.rex >> 2) & 1,
            Field::B => p.rex & 1,
            Field::L => p.l,
            Field::Vused => u8::from(p.v != 0),
            Field::Mod => next? >> 6,
            Field::Reg => (next? >> 3) & 7,
            Field::Rm => next? & 7,
        };
        id = EDGES[usize::from(base) + usize::from(value)];
    }
    (id != 0).then(|| &FORMS[id as usize - 1])
}
