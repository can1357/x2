//! Machine instruction encoding, disassembly and CPU feature detection for x2's native targets.
//!
//! [`arm64`] and [`x64`] both work on either host. Their emitters write backwards into a
//! caller's slice; their decoders return inline text and resolve PC-relative targets without
//! allocating. [`decode`] selects the host architecture. Undecodable input advances by one
//! word on A64 or one byte on x86-64.

#![cfg_attr(all(test, target_arch = "aarch64"), feature(stdarch_aarch64_feature_detection))]

use core::fmt::Write as _;
mod text;
pub use text::Text;

pub mod arm64;
pub mod x64;

/// One decoded instruction.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Decoded {
    /// Bytes it occupies: 4 on arm64; 1 to 15 on x86-64 (1 for an undecodable byte).
    pub len: usize,
    /// Assembly text in Arm or Intel syntax, with
    /// branch displacements relative as in the goldens (`b.ne #2164`, `jne 16`).
    pub text: Text,
    /// The absolute target of a PC-relative branch or address (`pc` plus the displacement), for
    /// listings to name what it reaches (an exit stub, the loop start).
    pub target: Option<u64>,
}

impl Decoded {
    /// One byte that decodes as nothing (`.byte 0x..`).
    pub fn byte(byte: u8) -> Self {
        let mut text = Text::new();
        write!(text, ".byte 0x{byte:02x}").expect("fixed length");
        Self {
            len: 1,
            text,
            target: None,
        }
    }
}

/// Resolves the first instruction's PC-relative target on the host ISA, without formatting.
pub fn relative_target(code: &[u8], pc: u64) -> Option<u64> {
    cfg_select! {
        target_arch = "aarch64" => {
            arm64::relative_target(u32::from_le_bytes(*code.first_chunk()?), pc)
        }
        _ => x64::relative_target(&x64::instruction(code)?, pc),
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
