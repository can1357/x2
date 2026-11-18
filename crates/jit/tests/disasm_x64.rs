//! The x86-64 disassembler against every line of the emitter goldens (`tests/goldens/x64`):
//! each encoding decodes to exactly its bytes, with the golden's text (or, where the golden's
//! input spelling is not what a disassembler prints, `llvm-mc --output-asm-variant=1`'s) and the
//! absolute target of every branch and RIP-relative operand.

use std::fs;
use std::path::Path;

use jit::disasm::{Decoded, x64::decode};

const PC: u64 = 0x1_0000;

/// `nops N` (the assembler's `.nops`, 10-byte NOPs then the remainder) as llvm-mc prints each
/// NOP of length 1 to 10.
const NOPS: [&str; 10] = [
    "nop",
    "nop",
    "nop dword ptr [rax]",
    "nop dword ptr [rax]",
    "nop dword ptr [rax + rax]",
    "nop word ptr [rax + rax]",
    "nop dword ptr [rax]",
    "nop dword ptr [rax + rax]",
    "nop word ptr [rax + rax]",
    "nop word ptr cs:[rax + rax]",
];

/// The exception table: golden input spellings llvm-mc disassembles differently, rewritten to
/// llvm-mc's text. Returns the expected text and, for `end±N` branches, the displacement.
fn llvm_spelling(golden: &str, bytes: &[u8]) -> (String, Option<i64>) {
    // `jmp32 end+N` / `jcc end+N`: a label `N` bytes past the instruction's end; llvm-mc prints
    // the bare displacement and no `32` size suffix (the length shows in the bytes).
    if let Some((mnem, rest)) = golden.split_once(" end") {
        let disp: i64 = rest
            .trim_start_matches('+')
            .parse()
            .expect("branch displacement");
        let mnem = mnem.strip_suffix("32").unwrap_or(mnem);
        return (format!("{mnem} {disp}"), Some(disp));
    }
    // `[base + 1*index]`: llvm-mc omits a unit scale.
    let mut text = golden.replace(" 1*", " ");
    // `shl r, 1` (`D1 /4`): llvm-mc prints the implicit-count form without the count.
    if bytes.iter().find(|&&b| b & 0xf0 != 0x40) == Some(&0xd1) {
        text = text.strip_suffix(", 1").expect("shift by one").to_owned();
    }
    // `xchg r, rax` (`90+r`): llvm-mc puts the accumulator first; `xchg rax, rax` is `nop`.
    if let Some(ops) = text.strip_prefix("xchg ")
        && bytes
            .iter()
            .find(|&&b| b & 0xf0 != 0x40)
            .is_some_and(|b| b & 0xf8 == 0x90)
    {
        let (a, b) = ops.split_once(", ").expect("two operands");
        let (acc, other) = if matches!(a, "rax" | "eax") {
            (a, b)
        } else {
            (b, a)
        };
        text = if acc == other {
            "nop".into()
        } else {
            format!("xchg {acc}, {other}")
        };
    }
    (text, None)
}

fn hex(text: &str) -> Vec<u8> {
    text.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).expect("hex byte"))
        .collect()
}

#[test]
fn every_golden_encoding_decodes_back() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/goldens/x64");
    let mut files: Vec<_> = fs::read_dir(&dir)
        .expect("goldens")
        .map(|e| e.expect("entry").path())
        .collect();
    files.sort();
    let mut lines = 0;
    let mut failures = Vec::new();
    for file in files {
        for line in fs::read_to_string(&file).expect("golden file").lines() {
            let (asm, bytes) = line.split_once(" => ").expect("`asm => hex` line");
            let bytes = hex(bytes);
            lines += 1;
            if let Some(n) = asm.strip_prefix("nops ") {
                let n: usize = n.parse().expect("nop length");
                let mut at = 0;
                for len in std::iter::repeat_n(10, n / 10).chain((n % 10 > 0).then_some(n % 10)) {
                    let want = Decoded {
                        len,
                        text: NOPS[len - 1].into(),
                        target: None,
                    };
                    let got = decode(&bytes[at..], PC);
                    if got != want {
                        failures.push(format!("{line}: {got:?}"));
                    }
                    at += len;
                }
                continue;
            }
            let (text, rel) = llvm_spelling(asm, &bytes);
            let next = PC + bytes.len() as u64;
            let target = rel
                .or_else(|| {
                    if text.contains("[rip]") {
                        return Some(0);
                    }
                    let at = text.find("[rip ")?;
                    let disp = text[at + 5..].split(']').next()?.replace(' ', "");
                    disp.parse().ok()
                })
                .map(|disp| next.wrapping_add_signed(disp));
            let want = Decoded {
                len: bytes.len(),
                text,
                target,
            };
            let got = decode(&bytes, PC);
            if got != want {
                failures.push(format!("{line}: {got:?}"));
            }
        }
    }
    assert!(lines > 8000, "goldens missing: {lines} lines");
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn unknown_and_truncated_bytes_are_data() {
    for code in [
        &[0x06][..],
        &[0x0f, 0xff],
        &[0xf3, 0x90],
        &[0x48, 0x8b],
        &[0xe9, 0, 0],
        &[0xff, 0xc0],
    ] {
        assert_eq!(decode(code, PC), Decoded::byte(code[0]), "{code:02x?}");
    }
}
