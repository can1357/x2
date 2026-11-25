//! The x86-64 disassembler against every line of the emitter goldens (`tests/goldens/x64`):
//! each encoding decodes to exactly its bytes, with the golden's text (or, where the golden's
//! input spelling is not what a disassembler prints, `llvm-mc --output-asm-variant=1`'s) and the
//! absolute target of every branch and RIP-relative operand.

mod support;

use std::fs;

use isa::{Decoded, x64::decode};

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
                text: text.as_str().into(),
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
        &[0xc4, 0xe2, 0x7d, 0x98],
        &[0x48, 0x8b],
        &[0xe9, 0, 0],
        &[0x66; 16],
    ] {
        assert_eq!(decode(code, PC), Decoded::byte(code[0]), "{code:02x?}");
    }
}

#[test]
fn decoding_stops_at_the_architectural_length_limit() {
    let mut bytes = [0x66; 16];
    bytes[14] = 0x90;
    assert_eq!(decode(&bytes, PC).len, 15);
    // A following byte cannot complete an instruction that already occupies 15 bytes.
    bytes[14] = 0x0f;
    bytes[15] = 0x05;
    assert_eq!(decode(&bytes, PC), Decoded::byte(0x66));
}

#[test]
fn unsupported_extensions_do_not_consume_the_next_instruction() {
    for bytes in [
        &[0xd9, 0xe8, 0x90][..],                     // fld1 (x87)
        &[0x62, 0xf1, 0x7c, 0x48, 0x58, 0xc1, 0x90], // vaddps zmm0,zmm0,zmm1
        &[0xf3, 0x0f, 0x1e, 0xfa, 0x90],             // endbr64, not a reserved NOP
    ] {
        assert_eq!(decode(bytes, PC), Decoded::byte(bytes[0]));
    }
}

#[test]
fn only_the_rex_adjacent_to_the_opcode_selects_low_byte_registers() {
    assert_eq!(decode(&[0x40, 0x66, 0x88, 0xe0], PC).text, "mov al, ah");
    assert_eq!(decode(&[0x66, 0x40, 0x88, 0xe0], PC).text, "mov al, spl");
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
fn operand_size_and_mandatory_prefixes_are_independent() {
    for (opcode, mnemonic) in [(0xb8, "popcnt"), (0xbc, "tzcnt"), (0xbd, "lzcnt")] {
        for (a, b) in [(0x66, 0xf3), (0xf3, 0x66)] {
            let got = decode(&[a, b, 0x0f, opcode, 0xc1], PC);
            assert_eq!(got.len, 5);
            assert_eq!(got.text, format!("{mnemonic} ax, cx"));
        }
    }
    assert_eq!(decode(&[0x0f, 0xbc, 0xc1], PC).text, "bsf eax, ecx");
    assert_eq!(decode(&[0x0f, 0xbd, 0xc1], PC).text, "bsr eax, ecx");
}

#[test]
fn non_emitter_encodings_and_truncation() {
    let cases: &[(&[u8], &str)] = &[
        (&[0xf3, 0x90], "pause"),
        (&[0xff, 0xc0], "inc eax"),
        (&[0x0f, 0x16, 0xc1], "movlhps xmm0, xmm1"),
        (&[0x66, 0x0f, 0xdf, 0x01], "pandn xmm0, xmmword ptr [rcx]"),
        (
            &[0x66, 0x0f, 0x3a, 0x40, 0xc1, 0xff],
            "dpps xmm0, xmm1, 255",
        ),
        (&[0xc5, 0xfc, 0x58, 0xc1], "vaddps ymm0, ymm0, ymm1"),
        // Register and memory widths come from each form, not just VEX.L or the XMM width.
        (
            &[0xc4, 0x41, 0x78, 0x13, 0x13],
            "vmovlps qword ptr [r11], xmm10",
        ),
        (
            &[0xc4, 0xc1, 0x6a, 0x53, 0x0f],
            "vrcpss xmm1, xmm2, dword ptr [r15]",
        ),
        (
            &[0xc4, 0xe3, 0x71, 0x21, 0x07, 0x80],
            "vinsertps xmm0, xmm1, dword ptr [rdi], 128",
        ),
        (
            &[0x66, 0x45, 0x0f, 0x3a, 0x16, 0xee, 0x02],
            "pextrd r14d, xmm13, 2",
        ),
        (&[0x49, 0x0f, 0x6e, 0xcc], "movq mm1, r12"),
        (&[0x4d, 0x0f, 0x50, 0xcc], "movmskps r9d, xmm12"),
        (
            &[0x66, 0x0f, 0x38, 0x14, 0x10],
            "blendvps xmm2, xmmword ptr [rax], xmm0",
        ),
        (
            &[0xc4, 0x43, 0xf9, 0x14, 0xe1, 0x35],
            "vpextrb r9d, xmm12, 53",
        ),
        (
            &[0xc4, 0x43, 0xf9, 0x60, 0xcc, 0x35],
            "vpcmpestrmq xmm9, xmm12, 53",
        ),
        (
            &[0xc4, 0xc3, 0x75, 0x4a, 0x7c, 0x12, 0x05, 0x61],
            "vblendvps ymm7, ymm1, ymmword ptr [r10 + rdx + 5], ymm6",
        ),
        (
            &[0xc4, 0xe2, 0x75, 0x98, 0x00],
            "vfmadd132ps ymm0, ymm1, ymmword ptr [rax]",
        ),
        (
            &[0xc4, 0xc2, 0xe0, 0xf2, 0x01],
            "andn rax, rbx, qword ptr [r9]",
        ),
        (
            &[0xc4, 0xe2, 0xe2, 0xf5, 0x07],
            "pext rax, rbx, qword ptr [rdi]",
        ),
        (
            &[0xc4, 0xc3, 0xfb, 0xf0, 0x01, 0x05],
            "rorx rax, qword ptr [r9], 5",
        ),
    ];
    for &(bytes, expected) in cases {
        let got = decode(bytes, PC);
        assert_eq!(got.len, bytes.len(), "{bytes:02x?}");
        assert_eq!(got.text, expected);
        assert_eq!(got.target, None);
        for len in 1..bytes.len() {
            assert_eq!(
                decode(&bytes[..len], PC),
                Decoded::byte(bytes[0]),
                "{bytes:02x?} at {len}"
            );
        }
    }
}

/// Independently assembled with `clang -cc1as -triple x86_64 -show-encoding`.
#[test]
fn bit_test_group_uses_integer_operand_size() {
    let cases: &[(&[u8], &str, Option<u64>)] = &[
        (&[0x66, 0x41, 0x0f, 0xba, 0xe1, 0x0f], "bt r9w, 15", None),
        (&[0x41, 0x0f, 0xba, 0xeb, 0x1f], "bts r11d, 31", None),
        (&[0x49, 0x0f, 0xba, 0xf5, 0x3f], "btr r13, 63", None),
        (
            &[0x66, 0x41, 0x0f, 0xba, 0x7c, 0x7c, 0x0a, 0x05],
            "btc word ptr [r12 + 2*rdi + 10], 5",
            None,
        ),
        (
            &[0xf0, 0x41, 0x0f, 0xba, 0x28, 0x11],
            "lock bts dword ptr [r8], 17",
            None,
        ),
        (
            &[0x48, 0x0f, 0xba, 0x35, 0xf5, 0xff, 0xff, 0xff, 0x2a],
            "btr qword ptr [rip - 11], 42",
            Some(PC - 2),
        ),
        // REX.W takes priority over a redundant operand-size override.
        (&[0x66, 0x49, 0x0f, 0xba, 0xf5, 0x3f], "btr r13, 63", None),
    ];
    for &(bytes, text, target) in cases {
        assert_eq!(
            decode(bytes, PC),
            Decoded {
                len: bytes.len(),
                text: text.into(),
                target
            }
        );
    }
}

#[test]
fn prefixes_have_opcode_and_operand_specific_meanings() {
    for (code, text) in [
        (
            &[0xf2, 0xf0, 0x01, 0x08][..],
            "xacquire lock add dword ptr [rax], ecx",
        ),
        (
            &[0xf3, 0xf0, 0x48, 0x83, 0x2e, 4],
            "xrelease lock sub qword ptr [rsi], 4",
        ),
        (&[0xf2, 0x87, 0x01], "xacquire xchg dword ptr [rcx], eax"),
        (&[0xf3, 0x89, 0x0a], "xrelease mov dword ptr [rdx], ecx"),
        (&[0xf3, 0xb8, 0x01, 0, 0, 0], "mov eax, 1"),
        (&[0xf3, 0xa4], "rep movsb"),
        (&[0xf2, 0xae], "repne scasb"),
    ] {
        assert_eq!(
            decode(code, PC),
            Decoded {
                len: code.len(),
                text: text.into(),
                target: None
            }
        );
    }
    for code in [&[0xf0, 0x01, 0xc8][..], &[0xf0, 0x0f, 0xba, 0x20, 0x01]] {
        assert_eq!(decode(code, PC), Decoded::byte(0xf0), "{code:02x?}");
    }
}

#[test]
fn branch_and_memory_targets_use_next_ip_with_architectural_wraparound() {
    let pc = u64::MAX - 2;
    let cases: &[(&[u8], &str, Option<u64>)] = &[
        (&[0xe2, 0xfe], "loop -2", Some(pc)),
        (&[0xe8, 0x02, 0, 0, 0], "call 2", Some(4)),
        (
            &[0xff, 0x15, 0xff, 0xff, 0xff, 0xff],
            "call qword ptr [rip - 1]",
            Some(2),
        ),
        (
            &[0xc5, 0xfc, 0x58, 0x05, 4, 0, 0, 0],
            "vaddps ymm0, ymm0, ymmword ptr [rip + 4]",
            Some(9),
        ),
        (
            &[0x67, 0x8b, 0x05, 0xf0, 0xff, 0xff, 0xff],
            "mov eax, dword ptr [eip - 16]",
            Some(0xffff_fff4),
        ),
        (&[0xff, 0xd0], "call rax", None),
    ];
    for &(bytes, text, target) in cases {
        assert_eq!(
            decode(bytes, pc),
            Decoded {
                len: bytes.len(),
                text: text.into(),
                target
            }
        );
    }
}
