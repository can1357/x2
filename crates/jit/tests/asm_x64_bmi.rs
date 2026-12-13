//! Inspect x86-64 instruction selection and cold paths, including on non-x86 hosts.
//! The forced code is only assembled and decoded, never executed.

use gc::{Heap, HeapConfig};
use jit::asm::x64::X64;
use jit::asm::{AllocFast, Input, Marks, assemble};
use isa::x64::decode;
use jit::ir::{IrRef, REF_BIAS};
use isa::x64::CpuFeatures;

const TRACE: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 37
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 i64 BSHL 0004 0005
0007 i64 BSHR 0006 0005
0008 i64 BSAR 0007 0005
0009 i64 BSHL 0008 K004
0010 > int CONV 0009 i64.int
0011 > int PSHL 0002 0005
0012 > int PSAR 0002 0005
0013 > tuple NEWTUPLE #2
0014 i64 CLZ 0004 #32
0015 i64 CTZ 0004 #64
0016 int CONV 0014 i64.int
0017 int CONV 0015 i64.int
snap 1 ins 0018 pc 1 top 6 depth 0 flags 0 count 0 mcofs 0 [ 0:0013 1:0011 2:0012 3:0010 4:0016 5:0017 ]
";

fn decode_range(buf: &[u8], mut pos: usize, end: usize) -> Vec<isa::Text> {
    let mut code = Vec::new();
    while pos < end {
        let d = decode(&buf[pos..end], pos as u64);
        pos += d.len;
        code.push(d.text);
    }
    code
}

/// Decode just the machine instructions attributed to IR instruction `n`.
fn listing(buf: &[u8], marks: &Marks, n: u16) -> Vec<isa::Text> {
    let r = IrRef(REF_BIAS + n);
    let mut end = marks.tail;
    for &(ir, pos) in &marks.ins {
        if ir == r {
            return decode_range(buf, pos, end);
        }
        end = pos;
    }
    panic!("IR {n} emitted no code");
}

fn input(alloc: Option<AllocFast>) -> Input<'static> {
    Input {
        calls: jit::helpers::table(),
        code_addr: 0,
        parent: None,
        link: None,
        rebase: false,
        job_end: false,
        uprec: None,
        downrec: None,
        alloc,
        room_check: None,
        marks: true,
        samples: 0,
        vector_header: None,
    }
}

#[test]
fn cold_barrier_preserves_an_invariant_used_only_before_it() {
    let mut ir = jit::ir::parse::parse("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > list SLOAD #1 #0x1
snap 1 ins 0004 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0004 > nil LOOP
0005 nil XSTORE 0000 0002
0006 nil OBAR 0003
").expect("IR");
    let mut buf = [0; 4096];
    let backend = X64::new(&mut buf, 0, 1, 0, CpuFeatures::BASELINE);
    let (assembled, _) = assemble(&mut ir, backend, input(None)).expect("assembles");
    let marks = assembled.marks.expect("instruction ranges");
    let hot = listing(&buf, &marks, 6);
    assert!(matches!(hot.as_slice(), [test, branch]
        if test.starts_with("test ") && branch.starts_with("jne ")));

    // At OBAR in the backwards pass no XMM register is live yet. The call must save and
    // restore the XMM assigned by XSTORE, or the next iteration stores a clobbered value.
    let cold = decode_range(&buf, assembled.code_start, assembled.start);
    assert!(cold.iter().any(|s| s.starts_with("movsd ") && s.contains("[rsp") && s.contains(", xmm")));
    assert!(cold.iter().any(|s| s.starts_with("movsd xmm") && s.contains("[rsp")));
}

#[test]
fn shifts_bit_counts_and_sparse_alloc_gate_cpu_instructions_independently() {
    let heap = Heap::new(HeapConfig {
        reserve_bytes: 1 << 24,
        ..HeapConfig::default()
    })
    .expect("heap");
    for (bmi1, bmi2) in [(false, false), (true, false), (false, true), (true, true)] {
        let features = CpuFeatures {
            bmi1,
            bmi2,
            lzcnt: bmi2, // Exercise LZCNT both with and without BMI1.
            ..CpuFeatures::BASELINE
        };
        let mut ir = jit::ir::parse::parse(TRACE).expect("IR");
        let mut buf = [0; 8192];
        let backend = X64::new(&mut buf, 0, 1, 0, features);
        let input = input(Some(AllocFast {
            heap: &raw const heap,
            tuple_type: 0,
            list_type: 0,
            dict_type: 0,
            function_type: 0,
            dunder_name: 0,
            function_version: 0,
            function_watch: 0,
        }));
        let (assembled, _) = assemble(&mut ir, backend, input).expect("assembles");
        let marks = assembled.marks.expect("instruction ranges");
        let has = |n, op, suffix| {
            listing(&buf, &marks, n)
                .iter()
                .any(|s| s.starts_with(op) && s.ends_with(suffix))
        };
        let raw = [
            (6, "shl ", "shlx "),
            (7, "shr ", "shrx "),
            (8, "sar ", "sarx "),
        ];
        for (n, legacy, bmi) in raw {
            assert_eq!(has(n, bmi, ""), bmi2);
            assert_eq!(has(n, legacy, ", cl"), !bmi2);
        }
        assert!(has(9, "shl ", ", 37")); // Immediate raw shifts stay immediate.
        assert!(has(11, "shl ", ", cl") && has(11, "sar ", ", cl")); // Python overflow check.
        assert!(has(12, "sar ", ", cl")); // Python clamped count.

        assert!(has(13, "cmp ", ""));
        assert!(has(13, "jae ", ""));
        let cold = decode_range(&buf, marks.alloc_cold.expect("allocation cold path"), assembled.start);
        for (op, enabled) in [("blsr ", bmi1), ("tzcnt ", bmi1), ("bsf ", !bmi1)] {
            assert!(!has(13, op, ""), "{op}must stay out of the hot path");
            assert_eq!(cold.iter().any(|s| s.starts_with(op)), enabled, "{op}cold path");
        }

        for (n, legacy, single, enabled) in [
            (14, "bsr ", "lzcnt ", features.lzcnt),
            (15, "bsf ", "tzcnt ", bmi1),
        ] {
            assert_eq!(has(n, single, ""), enabled);
            assert_eq!(has(n, legacy, ""), !enabled);
            assert_eq!(has(n, "cmovne ", ""), !enabled, "legacy zero handling");
        }
    }
}
