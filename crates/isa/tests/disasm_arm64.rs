//! The `AArch64` disassembler against the emitter goldens: every `assembly => hex word` line of
//! `tests/goldens/arm64/*.txt` must decode to its assembly, or to the preferred spelling
//! recorded in `disasm_arm64_exceptions.txt`. MOV/MOVI constants may use equivalent numeric
//! spellings at the destination width; PC-relative forms must report their absolute target.

mod support;

use std::collections::HashMap;
use std::fs;

use isa::arm64::{decode, relative_target};

/// The absolute target the golden line's PC-relative operand reaches from `pc`, if it has one.
fn expected_target(text: &str, pc: u64) -> Option<u64> {
    let mnemonic = text.split_whitespace().next()?;
    let relative = matches!(
        mnemonic,
        "b" | "bl" | "cbz" | "cbnz" | "tbz" | "tbnz" | "adr" | "adrp"
    ) || mnemonic.starts_with("b.")
        || (matches!(mnemonic, "ldr" | "ldrsw") && !text.contains('['));
    if !relative {
        return None;
    }
    let offset: i64 = text.rsplit('#').next()?.parse().ok()?;
    let base = if mnemonic == "adrp" { pc & !0xfff } else { pc };
    Some(base.wrapping_add_signed(offset))
}

/// LLVM sometimes prints a signed value where Arm uses an unsigned decimal or hex
/// bit pattern. Keep checking the complete instruction, register and immediate value.
fn mov_constant(text: &str) -> Option<(&str, i128)> {
    let (head, literal) = text.split_once(", #")?;
    let width = if head.starts_with("mov w") {
        32
    } else if head.starts_with("mov x") || head == "mov sp" || head.starts_with("movi d")
        || (head.starts_with("movi v") && head.ends_with("2d"))
    {
        64
    } else {
        return None;
    };
    let value = if let Some(hex) = literal.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).ok()?
    } else {
        literal.parse::<i128>().ok()?
    };
    let mask = (1_i128 << width) - 1;
    (-(1_i128 << (width - 1))..=mask)
        .contains(&value)
        .then_some((head, value & mask))
}

#[test]
fn goldens_decode() {
    let exceptions: HashMap<&str, &str> = include_str!("disasm_arm64_exceptions.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once(" => "))
        .collect();
    let dir = support::goldens("arm64");
    let mut paths: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    let (mut checked, mut failures) = (0usize, Vec::new());
    let mut pc = 0x1_0000_0ff0u64;
    for path in paths {
        for line in fs::read_to_string(&path).unwrap().lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (golden, hex) = line.split_once(" => ").expect("golden line");
            let word = u32::from_str_radix(hex, 16).expect("hex word");
            let expected = exceptions.get(golden).copied().unwrap_or(golden);
            let decoded = decode(word, pc);
            assert_eq!(decoded.len, 4);
            let target = expected_target(golden, pc);
            assert_eq!(relative_target(word, pc), target, "{golden}");
            let same_spelling = decoded.text == expected
                || mov_constant(expected)
                    .is_some_and(|expected| mov_constant(&decoded.text) == Some(expected));
            if !same_spelling || decoded.target != target {
                failures.push(format!(
                    "{hex}: want `{expected}` {target:x?}, got `{}` {:x?}",
                    decoded.text, decoded.target
                ));
            }
            checked += 1;
            pc += 4;
        }
    }
    assert!(checked > 5000, "only {checked} golden lines");
    assert!(
        failures.is_empty(),
        "{} of {checked} mismatched:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn unknown_words_are_data() {
    // 0x1e42_7c00 would be `scvtf d0, w0, #33`: a W source has at most 32 fractional bits.
    for word in [
        0xffff_ffff,
        0x1240_0020, // N=1 in a W logical immediate
        0x2e02_4020, // EXT with Q=0 and a byte index of 8
        0x1e22_4000,
        0x1e42_7c00,
        0xdc00_0000, // reserved SIMD literal, not a PC-relative target
        0xd503_233f, // paciasp: valid but outside x2's emitter profile
    ] {
        let decoded = decode(word, 0);
        assert_eq!(decoded.text, format!(".word 0x{word:08x}"));
        assert_eq!((decoded.len, decoded.target), (4, None));
        assert_eq!(relative_target(word, 0), None);
    }
}

#[test]
fn cssc_and_advanced_simd_and_system_decode() {
    // `llvm-mc --triple=aarch64 -mattr=+cssc -show-encoding`. Include every CSSC
    // encoding, not just the signed register min/max forms used by the JIT.
    for (word, text) in [
        (0x5ac0_20c5, "abs w5, w6"),
        (0x5ac0_1cc5, "cnt w5, w6"),
        (0x5ac0_18c5, "ctz w5, w6"),
        (0x1ac7_60c5, "smax w5, w6, w7"),
        (0x11c2_00c5, "smax w5, w6, #-128"),
        (0x1ac7_68c5, "smin w5, w6, w7"),
        (0x11c9_fcc5, "smin w5, w6, #127"),
        (0x1ac7_64c5, "umax w5, w6, w7"),
        (0x11c7_fcc5, "umax w5, w6, #255"),
        (0x1ac7_6cc5, "umin w5, w6, w7"),
        (0x11cc_04c5, "umin w5, w6, #1"),
        (0xdac0_20c5, "abs x5, x6"),
        (0xdac0_1cc5, "cnt x5, x6"),
        (0xdac0_18c5, "ctz x5, x6"),
        (0x9ac7_60c5, "smax x5, x6, x7"),
        (0x91c2_00c5, "smax x5, x6, #-128"),
        (0x9ac7_68c5, "smin x5, x6, x7"),
        (0x91c9_fcc5, "smin x5, x6, #127"),
        (0x9ac7_64c5, "umax x5, x6, x7"),
        (0x91c7_fcc5, "umax x5, x6, #255"),
        (0x9ac7_6cc5, "umin x5, x6, x7"),
        (0x91cc_04c5, "umin x5, x6, #1"),
        (0x4e20_8400, "add v0.16b, v0.16b, v0.16b"),
        (0x4e01_0c01, "dup v1.16b, w0"),
        (0x6e21_8c00, "cmeq v0.16b, v0.16b, v1.16b"),
        (0x6e22_3400, "cmhi v0.16b, v0.16b, v2.16b"),
        (0x6e21_8400, "sub v0.16b, v0.16b, v1.16b"),
        (0x6e30_a800, "umaxv b0, v0.16b"),
        (0x6e31_a800, "uminv b0, v0.16b"),
        (0x4fa2_1820, "fmla v0.4s, v1.4s, v2.s[3]"),
        (0x4e06_2083, "tbl v3.16b, {v4.16b, v5.16b}, v6.16b"),
        (0x4e69_0d07, "sqadd v7.8h, v8.8h, v9.8h"),
        (0x4cdf_4a0d, "ld3 { v13.4s, v14.4s, v15.4s }, [x16], #48"),
        (0xd503_3fdf, "isb"),
        (0xd503_3bbf, "dmb ish"),
        (0xd53b_d045, "mrs x5, tpidr_el0"),
        (0, "udf #0"),
    ] {
        let decoded = decode(word, 0x1000);
        assert_eq!(decoded.text, text, "{word:08x}");
        assert_eq!((decoded.len, decoded.target), (4, None));
    }
}

#[test]
fn relative_literals_and_wrapping_targets() {
    for (word, pc, text, target) in [
        (0xd8ff_ff80, 4, "prfm pldl1keep, #-16", u64::MAX - 11),
        (0x9c00_00b3, u64::MAX - 3, "ldr q19, #20", 16),
        (0xb000_0000, u64::MAX - 3, "adrp x0, #4096", 0),
    ] {
        let decoded = decode(word, pc);
        assert_eq!(decoded.text, text, "{word:08x}");
        assert_eq!((decoded.len, decoded.target), (4, Some(target)));
        assert_eq!(relative_target(word, pc), Some(target));
    }
}

#[test]
fn single_precision_and_neon_helpers_decode() {
    // Words from `clang -c -target arm64-apple-macos`; text in `llvm-mc` spelling.
    let cases: [(u32, &str); 31] = [
        (0x1e23_2841, "fadd s1, s2, s3"),
        (0x1e31_881f, "fnmul s31, s0, s17"),
        (0x1e26_68a4, "fmaxnm s4, s5, s6"),
        (0x1e21_c041, "fsqrt s1, s2"),
        (0x1e27_c083, "frinti s3, s4"),
        (0x1e21_43c0, "fneg s0, s30"),
        (0x1e20_4107, "fmov s7, s8"),
        (0x1e22_2020, "fcmp s1, s2"),
        (0x1e20_2078, "fcmpe s3, #0.0"),
        (0x1e23_bc41, "fcsel s1, s2, s3, lt"),
        (0x1e22_c041, "fcvt d1, s2"),
        (0x1e62_4083, "fcvt s3, d4"),
        (0x1e38_0041, "fcvtzs w1, s2"),
        (0x9e39_0083, "fcvtzu x3, s4"),
        (0x9e30_00c5, "fcvtms x5, s6"),
        (0x1e22_0041, "scvtf s1, w2"),
        (0x9e23_0083, "ucvtf s3, x4"),
        (0x1e27_00c5, "fmov s5, w6"),
        (0x1e26_0107, "fmov w7, s8"),
        (0x1e27_03e9, "fmov s9, wzr"),
        (0xbd40_0841, "ldr s1, [x2, #8]"),
        (0xbd3f_ffe3, "str s3, [sp, #16380]"),
        (0xbc5f_c0a4, "ldur s4, [x5, #-4]"),
        (0xbc1f_8ce6, "str s6, [x7, #-8]!"),
        (0xbc40_4528, "ldr s8, [x9], #4"),
        (0xbc6c_796a, "ldr s10, [x11, x12, lsl #2]"),
        (0xbc2f_c9cd, "str s13, [x14, w15, sxtw]"),
        (0x0e20_5841, "cnt v1.8b, v2.8b"),
        (0x0e31_b883, "addv b3, v4.8b"),
        (0x0e01_3cc5, "umov w5, v6.b[0]"),
        (0x2e69_1d07, "bsl v7.8b, v8.8b, v9.8b"),
    ];
    for (word, text) in cases {
        let decoded = decode(word, 0x1000);
        assert_eq!(decoded.text, text, "{word:08x}");
        assert_eq!((decoded.len, decoded.target), (4, None));
    }
    let literal = decode(0x1c00_0041, 0x1000);
    assert_eq!(literal.text, "ldr s1, #8");
    assert_eq!(literal.target, Some(0x1008));
    // Mismatched widths are not `fmov` bit copies.
    for word in [0x9e26_0107u32, 0x1e66_0107] {
        assert_eq!(decode(word, 0).text, format!(".word 0x{word:08x}"));
    }
}

