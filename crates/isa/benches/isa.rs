//! Compare identical workloads with `cargo bench -p isa --bench isa` on each revision.

#[path = "../tests/support/mod.rs"]
mod support;
use std::hint::black_box;
use std::time::{Duration, Instant};

use isa::{arm64 as a, x64 as x};

fn measure(name: &str, mut run: impl FnMut() -> usize) {
    let mut samples = [0.0; 9];
    for ns in &mut samples {
        let start = Instant::now();
        let mut instructions = 0;
        while start.elapsed() < Duration::from_millis(100) {
            instructions += run();
        }
        *ns = start.elapsed().as_secs_f64() * 1e9 / instructions as f64;
    }
    samples.sort_unstable_by(f64::total_cmp);
    println!(
        "{name}: {:.2} ns/instruction (median of {})",
        samples[4],
        samples.len()
    );
}

fn assemble_arm64() -> usize {
    let mut buf = [0; 4 * 4 * 128];
    let mut e = a::Emitter::new(&mut buf, 0);
    for n in 0..128 {
        let i = black_box(n);
        let r = a::Gpr::x((i & 15) as u8).unwrap();
        let d = a::Fpr::d((i & 15) as u8).unwrap();
        e.put(a::add_imm(a::AddSub::Add, a::Width::X, r, r, i, false).unwrap());
        e.put(
            a::ldst(
                a::IntMem::LdrX,
                r,
                a::Addr::Scaled(a::Gpr::SP, i64::from(i) * 8),
            )
            .unwrap(),
        );
        e.put(a::fp2(a::Fp2::Fadd, d, d, a::Fpr::d(1).unwrap()));
        e.put(a::b_cond(a::Cond::Ne, -4 * i64::from(i)).unwrap());
    }
    let at = e.finish().unwrap();
    black_box(&buf[at..]);
    4 * 128
}

fn assemble_x64() -> usize {
    let mut buf = [0; 15 * 4 * 128];
    let mut e = x::Emitter::new(&mut buf, 0);
    for n in 0..128 {
        let i = black_box(n);
        let r = x::Gpr::ALL[(i & 15) as usize];
        let v = x::Xmm::new((i & 15) as u8).unwrap();
        e.alu_ri(x::Alu::Add, x::Width::W64, r, i);
        e.mov_rm(x::Width::W64, r, x::Mem::base(x::Gpr::RSP, 8 * i));
        e.sse_rr(x::SseOp::Add, v, x::Xmm::XMM1);
        e.jcc(x::Cond::Ne, e.addr().wrapping_sub(i as u64)).unwrap();
    }
    let at = e.finish().unwrap();
    black_box(&buf[at..]);
    4 * 128
}

fn main() {
    measure("arm64 encode", assemble_arm64);
    measure("x64 encode", assemble_x64);
    let arm64 = support::corpus("arm64");
    let (words, rest) = arm64.as_chunks::<4>();
    assert!(rest.is_empty());
    measure("arm64 decode operands", || {
        for (i, &word) in words.iter().enumerate() {
            let insn = a::instruction(u32::from_le_bytes(word), (i * 4) as u64)
                .expect("golden instruction");
            black_box(insn.operands());
        }
        words.len()
    });
    measure("arm64 decode + format", || {
        for (i, &word) in words.iter().enumerate() {
            let d = a::decode(u32::from_le_bytes(word), (i * 4) as u64);
            black_box((d.text.as_str(), d.target));
        }
        words.len()
    });
    let x64 = support::corpus("x64");
    measure("x64 decode operands", || {
        let mut at = 0;
        let mut count = 0;
        while at < x64.len() {
            let insn = x::instruction(&x64[at..]).expect("golden instruction");
            black_box(insn.operands());
            at += usize::from(insn.length);
            count += 1;
        }
        count
    });
    measure("x64 decode + format", || {
        let mut at = 0;
        let mut count = 0;
        while at < x64.len() {
            let d = x::decode(&x64[at..], at as u64);
            black_box((d.text.as_str(), d.target));
            at += d.len;
            count += 1;
        }
        count
    });
}
