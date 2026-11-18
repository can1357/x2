//! Disassemblers for the machine code the JIT emits (`--jit-dump=asm`, `--jit-perf` listings).
//!
//! One module per instruction set; both build on every host, like [`crate::emit`]. Each decodes
//! the forms the trace and baseline emitters produce, checked against the emitters' clang
//! goldens (`tests/goldens/`); any other word prints as data (`.word` / `.byte`), never as a
//! guess.

pub mod arm64;
pub mod x64;

/// One decoded instruction.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Decoded {
    /// Bytes it occupies: 4 on arm64; 1 to 15 on x86-64 (1 for an undecodable byte).
    pub len: usize,
    /// Assembly text in the system assembler's syntax (LLVM; Intel syntax on x86-64), with
    /// branch displacements relative as in the goldens (`b.ne #2164`, `jne 16`).
    pub text: String,
    /// The absolute target of a PC-relative branch or address (`pc` plus the displacement), for
    /// listings to name what it reaches (an exit stub, the loop start).
    pub target: Option<u64>,
}

impl Decoded {
    /// One byte that decodes as nothing (`.byte 0x..`).
    pub fn byte(byte: u8) -> Self {
        Self {
            len: 1,
            text: format!(".byte 0x{byte:02x}"),
            target: None,
        }
    }
}

/// Decodes the host instruction set's instruction at the start of `code`, which executes at
/// `pc`; `code` must not be empty.
pub fn decode(code: &[u8], pc: u64) -> Decoded {
    cfg_select! {
        target_arch = "aarch64" => match code.first_chunk::<4>() {
            Some(word) => arm64::decode(u32::from_le_bytes(*word), pc),
            None => Decoded::byte(code[0]),
        },
        _ => x64::decode(code, pc),
    }
}
