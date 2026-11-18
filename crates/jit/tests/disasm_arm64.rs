//! The `AArch64` disassembler against the emitter goldens: every `assembly => hex word` line of
//! `tests/goldens/arm64/*.txt` must decode to its assembly, or to the `llvm-mc --disassemble`
//! spelling recorded in `disasm_arm64_exceptions.txt` where the goldens use a non-preferred
//! spelling; PC-relative forms must report their absolute target.

mod support;

use std::collections::HashMap;
use std::fs;

use jit::disasm::arm64::decode;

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
            if decoded.text != expected || decoded.target != target {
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
        0x0000_0000,
        0xd503_3fdf,
        0x4e20_8400,
        0x1e22_4000,
        0x1e42_7c00,
    ] {
        let decoded = decode(word, 0);
        assert_eq!(decoded.text, format!(".word 0x{word:08x}"));
        assert_eq!((decoded.len, decoded.target), (4, None));
    }
}
