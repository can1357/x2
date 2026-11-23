//! The x86-64 disassembler against every line of the emitter goldens (`tests/goldens/x64`):
//! each encoding decodes to exactly its bytes, with the golden's text (or, where the golden's
//! input spelling is not what a disassembler prints, `llvm-mc --output-asm-variant=1`'s) and the
//! absolute target of every branch and RIP-relative operand.

mod support;

use std::fs;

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
    let dir = support::goldens("x64");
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

#[test]
fn single_precision_and_bit_count_forms_decode() {
    let cases: &[(&[u8], &str, Option<u64>)] = &[
        (&[0xf3, 0x41, 0x0f, 0x10, 0xc9], "movss xmm1, xmm9", None),
        (
            &[0xf3, 0x44, 0x0f, 0x10, 0x50, 0x08],
            "movss xmm10, dword ptr [rax + 8]",
            None,
        ),
        (
            &[0xf3, 0x41, 0x0f, 0x11, 0x5c, 0x8c, 0xf0],
            "movss dword ptr [r12 + 4*rcx - 16], xmm3",
            None,
        ),
        (&[0xf3, 0x0f, 0x58, 0xc1], "addss xmm0, xmm1", None),
        (&[0xf3, 0x45, 0x0f, 0x5c, 0xc7], "subss xmm8, xmm15", None),
        (
            &[0xf3, 0x0f, 0x59, 0x15, 0x40, 0x00, 0x00, 0x00],
            "mulss xmm2, dword ptr [rip + 64]",
            Some(PC + 8 + 64),
        ),
        (&[0xf3, 0x0f, 0x5e, 0xee], "divss xmm5, xmm6", None),
        (&[0xf3, 0x44, 0x0f, 0x51, 0xdc], "sqrtss xmm11, xmm4", None),
        (
            &[0xf3, 0x41, 0x0f, 0x5d, 0x4d, 0x00],
            "minss xmm1, dword ptr [r13]",
            None,
        ),
        (&[0xf3, 0x44, 0x0f, 0x5f, 0xf2], "maxss xmm14, xmm2", None),
        (&[0x0f, 0x54, 0xc1], "andps xmm0, xmm1", None),
        (
            &[0x44, 0x0f, 0x55, 0x08],
            "andnps xmm9, xmmword ptr [rax]",
            None,
        ),
        (&[0x41, 0x0f, 0x56, 0xd4], "orps xmm2, xmm12", None),
        (
            &[0x44, 0x0f, 0x57, 0x2d, 0x20, 0x00, 0x00, 0x00],
            "xorps xmm13, xmmword ptr [rip + 32]",
            Some(PC + 8 + 32),
        ),
        (&[0x41, 0x0f, 0x2e, 0xc1], "ucomiss xmm0, xmm9", None),
        (
            &[0x44, 0x0f, 0x2e, 0x64, 0x24, 0x08],
            "ucomiss xmm12, dword ptr [rsp + 8]",
            None,
        ),
        (&[0x0f, 0x2f, 0xdc], "comiss xmm3, xmm4", None),
        (
            &[0xf3, 0x41, 0x0f, 0x5a, 0xca],
            "cvtss2sd xmm1, xmm10",
            None,
        ),
        (
            &[0xf2, 0x44, 0x0f, 0x5a, 0xda],
            "cvtsd2ss xmm11, xmm2",
            None,
        ),
        (&[0xf3, 0x0f, 0x2a, 0xc0], "cvtsi2ss xmm0, eax", None),
        (&[0xf3, 0x4d, 0x0f, 0x2a, 0xca], "cvtsi2ss xmm9, r10", None),
        (
            &[0xf3, 0x0f, 0x2a, 0x13],
            "cvtsi2ss xmm2, dword ptr [rbx]",
            None,
        ),
        (
            &[0xf3, 0x49, 0x0f, 0x2a, 0x58, 0x10],
            "cvtsi2ss xmm3, qword ptr [r8 + 16]",
            None,
        ),
        (&[0xf3, 0x0f, 0x2c, 0xc1], "cvttss2si eax, xmm1", None),
        (&[0xf3, 0x4d, 0x0f, 0x2c, 0xcf], "cvttss2si r9, xmm15", None),
        (
            &[0xf3, 0x0f, 0x2c, 0x0a],
            "cvttss2si ecx, dword ptr [rdx]",
            None,
        ),
        (
            &[0xf3, 0x4c, 0x0f, 0x2c, 0x5d, 0xf8],
            "cvttss2si r11, dword ptr [rbp - 8]",
            None,
        ),
        (&[0xf3, 0x41, 0x0f, 0x2d, 0xd0], "cvtss2si edx, xmm8", None),
        (&[0xf3, 0x48, 0x0f, 0x2d, 0xc0], "cvtss2si rax, xmm0", None),
        (
            &[0xf3, 0x44, 0x0f, 0x2d, 0x36],
            "cvtss2si r14d, dword ptr [rsi]",
            None,
        ),
        (
            &[0xf3, 0x49, 0x0f, 0x2d, 0x3c, 0x47],
            "cvtss2si rdi, dword ptr [r15 + 2*rax]",
            None,
        ),
        (
            &[0x66, 0x0f, 0x3a, 0x0a, 0xc1, 0x09],
            "roundss xmm0, xmm1, 9",
            None,
        ),
        (
            &[0x66, 0x45, 0x0f, 0x3a, 0x0a, 0xd3, 0x0b],
            "roundss xmm10, xmm11, 11",
            None,
        ),
        (
            &[0x66, 0x0f, 0x3a, 0x0a, 0x50, 0x04, 0x0a],
            "roundss xmm2, dword ptr [rax + 4], 10",
            None,
        ),
        (&[0xf3, 0x0f, 0xb8, 0xc1], "popcnt eax, ecx", None),
        (&[0xf3, 0x4d, 0x0f, 0xb8, 0xc7], "popcnt r8, r15", None),
        (&[0xf3, 0x49, 0x0f, 0xb8, 0xc1], "popcnt rax, r9", None),
        (&[0xf3, 0x41, 0x0f, 0xbd, 0xda], "lzcnt ebx, r10d", None),
        (&[0xf3, 0x4c, 0x0f, 0xbd, 0xda], "lzcnt r11, rdx", None),
        (&[0xf3, 0x0f, 0xbc, 0xf7], "tzcnt esi, edi", None),
        (&[0xf3, 0x4d, 0x0f, 0xbc, 0xe5], "tzcnt r12, r13", None),
    ];
    for &(code, text, target) in cases {
        let want = Decoded {
            len: code.len(),
            text: text.into(),
            target,
        };
        assert_eq!(decode(code, PC), want, "{code:02x?}");
    }
}

#[test]
fn bit_counts_need_the_f3_prefix_and_no_operand_size_prefix() {
    // `66 F3 0F B8` (16-bit `popcnt`) is not emitted and decodes as data.
    let code = [0x66, 0xf3, 0x0f, 0xb8, 0xc1];
    assert_eq!(decode(&code, PC), Decoded::byte(0x66));
    // Without `F3` the same opcodes stay `bsf`/`bsr`.
    assert_eq!(decode(&[0x0f, 0xbc, 0xc1], PC).text, "bsf eax, ecx");
    assert_eq!(decode(&[0x0f, 0xbd, 0xc1], PC).text, "bsr eax, ecx");
}
