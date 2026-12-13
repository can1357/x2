//! Trace instruction selection and JIT register/exit layout on both targets.

use isa::x64::{Gpr, Xmm};
use jit::target::x64::{self as target, RegSet};

/// Inspect the exact code for the final IR instruction, without ever executing forced CSSC.
#[test]
fn cssc_selects_only_signed_integer_min_max() {
    use jit::asm::arm64::Arm64;
    use jit::asm::{Input, assemble};
    use isa::arm64::{CpuFeatures, decode};

    #[cfg(not(target_arch = "aarch64"))]
    assert_eq!(CpuFeatures::detect(), CpuFeatures::BASELINE);
    for features in [CpuFeatures::BASELINE, CpuFeatures { cssc: true, ..CpuFeatures::BASELINE }] {
        for (ty, op, condition) in [
            ("int", "MIN", "lt"),
            ("int", "MAX", "gt"),
            ("flt", "MIN", "mi"),
            ("flt", "MAX", "gt"),
        ] {
            let text = format!(
                "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > {ty} SLOAD #0 #0x1
0003 > {ty} SLOAD #1 #0x1
0004 {ty} {op} 0002 0003
snap 1 ins 0005 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 ]
"
            );
            let mut ir = jit::ir::parse::parse(&text).expect("parses");
            let mut buf = [0; 4096];
            let backend = Arm64::new(&mut buf, 0x1000, 1, 0x2000, features);
            let input = Input {
                calls: &[],
                code_addr: 0x3000,
                parent: None,
                link: None,
                rebase: false,
                job_end: false,
                uprec: None,
                downrec: None,
                alloc: None,
                room_check: None,
                marks: true,
                samples: 0,
                vector_header: None,
            };
            let (assembled, backend) = assemble(&mut ir, backend, input).expect("assembles");
            backend.e.finish().expect("fits");
            let marks = assembled.marks.expect("marks requested");
            let &(r, start) = marks.ins.first().expect("last IR instruction emitted");
            assert_eq!(ir.op(r).name(), op);
            let (words, rest) = buf[start..marks.tail].as_chunks::<4>();
            assert!(rest.is_empty());
            let code: Vec<_> = words
                .iter()
                .map(|&word| decode(u32::from_le_bytes(word), 0).text)
                .collect();
            if features.cssc && ty == "int" {
                let mnemonic = if op == "MIN" { "smin x" } else { "smax x" };
                assert!(code.len() == 1 && code[0].starts_with(mnemonic), "{code:?}");
            } else {
                let (cmp, select) = if ty == "int" {
                    ("cmp x", "csel x")
                } else {
                    ("fcmp d", "fcsel d")
                };
                assert_eq!(code.len(), 2, "{code:?}");
                assert!(code[0].starts_with(cmp), "{code:?}");
                assert!(
                    code[1].starts_with(select) && code[1].ends_with(condition),
                    "{code:?}"
                );
            }
        }
    }
}

#[test]
fn target_register_sets_match_the_contract() {
    use jit::target::arm64 as t;
    assert_eq!(t::ALLOCATABLE_GPRS.len(), 24);
    for reg in (0..=15).chain(21..=28) {
        assert!(t::ALLOCATABLE_GPRS.contains(reg), "x{reg}");
    }
    for reg in [16, 17, 18, 19, 20, 29, 30, 31] {
        assert!(!t::ALLOCATABLE.contains(reg), "x{reg}");
    }
    assert_eq!(t::ALLOCATABLE_FPRS.len(), 32);
    assert_eq!(
        t::ALLOCATABLE_CALLEE_SAVED,
        t::RegSet::range(21, 28).union(t::RegSet::range(40, 47))
    );
    assert_eq!(t::exit_offset(31), 248);
    assert_eq!(t::exit_offset(32 + 31), 504);
    assert_eq!(t::exit_offset(32), t::EXIT_FPR_OFFSET);
    assert_eq!(t::gpr_number(t::BASE), Some(19));
    assert_eq!(t::gpr_number(t::TH), Some(20));
    // Stub k sits at common + EXIT_COMMON_BYTES + 4k; lr after `bl handler` is common + 8.
    let common = 0x4000u64;
    for k in [0u64, 1, 77] {
        let saved_lr = common + t::EXIT_COMMON_BYTES as u64 + 4 * k + 4;
        assert_eq!(t::exit_number(common + 8, saved_lr), k);
        let far_lr = common + 12;
        let far_saved = common + t::EXIT_COMMON_FAR_BYTES as u64 + 4 * k + 4;
        assert_eq!(t::exit_number(far_lr, far_saved), k);
    }
    assert!(t::b_reaches(0, (1 << 27) - 4));
    assert!(!t::b_reaches(0, 1 << 27));
    assert!(t::tb_reaches(0x8000, 0));
    assert!(!t::bcond_reaches(0, 2));
}

#[test]
fn register_sets_follow_the_contract() {
    assert_eq!(target::ALLOCATABLE_GPRS.len(), 12);
    assert_eq!(target::ALLOCATABLE_FPRS.len(), 15);
    for reserved in [Gpr::RSP, Gpr::RBX, Gpr::R12, Gpr::R11] {
        assert!(!target::ALLOCATABLE.contains(reserved.code()));
        assert!(target::RESERVED.contains(reserved.code()));
    }
    assert!(!target::ALLOCATABLE.contains(target::xmm_number(Xmm::XMM15)));
    assert_eq!(
        target::ALLOCATABLE_CALLEE_SAVED,
        RegSet::gpr(Gpr::RBP)
            .union(RegSet::gpr(Gpr::R13))
            .union(RegSet::gpr(Gpr::R14))
            .union(RegSet::gpr(Gpr::R15))
    );
    assert!(target::SCRATCH.contains(Gpr::RAX.code()));
    assert!(target::SCRATCH.contains(32));
    assert_eq!(target::exit_offset(4), 32);
    assert_eq!(target::exit_offset(33), 264);
    assert_eq!(target::xmm_of(47), Some(Xmm::XMM15));
    assert_eq!(target::gpr_of(12), Some(Gpr::R12));
    assert!(target::rel32_reaches(0x1000, 0x1000 + i32::MAX as u64));
    assert!(!target::rel32_reaches(0x1000, 0x1000 + (1 << 31)));
}
