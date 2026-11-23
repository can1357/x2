//! The x86-64 encoder against goldens produced by the system assembler, plus branch patching,
//! constant loads and buffer limits.
//!
//! `tests/goldens/x64/*.txt` is written by `tools/golden_x64.py` (clang, Intel syntax). Each
//! line `<instruction> => <hex>` is parsed back into operands and mapped to one `Emitter` call
//! whose output must equal the assembler's bytes; every line is exercised.

mod support;

use std::fs;

use isa::x64::CpuFeatures;
use isa::x64::{
    Alu, Cond, EmitError, Emitter, Ext, FpCmp, Gpr, Mem, Parity, PatchError, PdOp, PsOp, Scale,
    Shift, ShiftX, SseOp, Width, Xmm, branch_target, fp_branch, retarget,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Size {
    None,
    Byte,
    Word,
    Dword,
    Qword,
    Xmmword,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    R(Width, Gpr),
    R16(Gpr),
    R8(Gpr),
    X(Xmm),
    M(Size, Mem),
    I(i128),
    End(i64),
}

fn gpr_named(name: &str) -> Option<Op> {
    Gpr::ALL.into_iter().find_map(|gpr| {
        if gpr.name(Width::W64) == name {
            Some(Op::R(Width::W64, gpr))
        } else if gpr.name(Width::W32) == name {
            Some(Op::R(Width::W32, gpr))
        } else if gpr.name16() == name {
            Some(Op::R16(gpr))
        } else if gpr.name8() == name {
            Some(Op::R8(gpr))
        } else {
            None
        }
    })
}

fn parse_gpr64(name: &str) -> Result<Gpr, String> {
    match gpr_named(name) {
        Some(Op::R(Width::W64, gpr)) => Ok(gpr),
        _ => Err(format!("not a 64-bit register: {name}")),
    }
}

fn parse_mem(text: &str) -> Result<Mem, String> {
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| format!("bad memory operand {text}"))?;
    let normalized = inner.replace(" - ", " + -");
    let mut rip = false;
    let mut base = None;
    let mut index = None;
    let mut disp: i64 = 0;
    for term in normalized.split(" + ") {
        if term == "rip" {
            rip = true;
        } else if let Some((factor, reg)) = term.split_once('*') {
            let factor: u8 = factor.parse().map_err(|_| format!("bad scale in {text}"))?;
            let scale = Scale::from_factor(factor).ok_or_else(|| format!("bad scale {text}"))?;
            index = Some((parse_gpr64(reg)?, scale));
        } else if let Ok(value) = term.parse::<i64>() {
            disp = value;
        } else {
            base = Some(parse_gpr64(term)?);
        }
    }
    let disp = i32::try_from(disp).map_err(|_| format!("displacement out of range: {text}"))?;
    let mem = match (rip, base, index) {
        (true, None, None) => Some(Mem::rip(disp)),
        (false, Some(base), None) => Some(Mem::base(base, disp)),
        (false, Some(base), Some((index, scale))) => Mem::indexed(base, index, scale, disp),
        (false, None, Some((index, scale))) => Mem::index_only(index, scale, disp),
        (false, None, None) => Some(Mem::absolute(disp)),
        _ => None,
    };
    mem.ok_or_else(|| format!("unencodable memory operand {text}"))
}

fn parse_operand(text: &str) -> Result<Op, String> {
    if let Some(rest) = text.strip_prefix("end") {
        let disp = rest
            .parse()
            .map_err(|_| format!("bad branch target {text}"))?;
        return Ok(Op::End(disp));
    }
    if let Some((size, mem)) = text.split_once(" ptr ") {
        let size = match size {
            "byte" => Size::Byte,
            "word" => Size::Word,
            "dword" => Size::Dword,
            "qword" => Size::Qword,
            "xmmword" => Size::Xmmword,
            _ => return Err(format!("bad operand size {size}")),
        };
        return Ok(Op::M(size, parse_mem(mem)?));
    }
    if text.starts_with('[') {
        return Ok(Op::M(Size::None, parse_mem(text)?));
    }
    if let Some(number) = text.strip_prefix("xmm") {
        let code: u8 = number.parse().map_err(|_| format!("bad register {text}"))?;
        return Xmm::new(code)
            .map(Op::X)
            .ok_or_else(|| format!("bad register {text}"));
    }
    if let Some(op) = gpr_named(text) {
        return Ok(op);
    }
    text.parse::<i128>()
        .map(Op::I)
        .map_err(|_| format!("bad operand {text}"))
}

fn imm<T: TryFrom<i128>>(value: i128) -> Result<T, String> {
    T::try_from(value).map_err(|_| format!("immediate {value} out of range"))
}

fn mem_width(size: Size) -> Result<Width, String> {
    match size {
        Size::Dword => Ok(Width::W32),
        Size::Qword => Ok(Width::W64),
        other => Err(format!("no integer width for {other:?}")),
    }
}

fn alu_op(name: &str) -> Option<Alu> {
    Some(match name {
        "add" => Alu::Add,
        "or" => Alu::Or,
        "adc" => Alu::Adc,
        "sbb" => Alu::Sbb,
        "and" => Alu::And,
        "sub" => Alu::Sub,
        "xor" => Alu::Xor,
        "cmp" => Alu::Cmp,
        _ => return None,
    })
}

fn shift_op(name: &str) -> Option<Shift> {
    Some(match name {
        "rol" => Shift::Rol,
        "ror" => Shift::Ror,
        "shl" => Shift::Shl,
        "shr" => Shift::Shr,
        "sar" => Shift::Sar,
        _ => return None,
    })
}

fn sse_op(name: &str) -> Option<SseOp> {
    Some(match name {
        "sqrtsd" => SseOp::Sqrt,
        "addsd" => SseOp::Add,
        "mulsd" => SseOp::Mul,
        "subsd" => SseOp::Sub,
        "minsd" => SseOp::Min,
        "divsd" => SseOp::Div,
        "maxsd" => SseOp::Max,
        _ => return None,
    })
}

fn pd_op(name: &str) -> Option<PdOp> {
    Some(match name {
        "unpcklpd" => PdOp::Unpckl,
        "unpckhpd" => PdOp::Unpckh,
        "sqrtpd" => PdOp::Sqrt,
        "divpd" => PdOp::Div,
        "andpd" => PdOp::And,
        "andnpd" => PdOp::Andn,
        "orpd" => PdOp::Or,
        "xorpd" => PdOp::Xor,
        _ => return None,
    })
}

fn cond_suffix(suffix: &str) -> Option<Cond> {
    Cond::ALL.into_iter().find(|cond| cond.suffix() == suffix)
}

const fn target_of(e: &Emitter, disp: i64) -> u64 {
    e.addr().wrapping_add(disp as u64)
}

fn branch_result(result: Result<(), EmitError>) -> Result<(), String> {
    result.map_err(|error| format!("branch error {error:?}"))
}

/// Emits the instruction described by `mnemonic` and `ops`.
fn dispatch(e: &mut Emitter, mnemonic: &str, ops: &[Op]) -> Result<(), String> {
    use Op::*;
    let features = CpuFeatures {
        sse4_1: true,
        avx: true,
        fma: true,
        bmi1: true,
        bmi2: true,
        popcnt: true,
        lzcnt: true,
    };
    let sse41 = features.sse41().ok_or("no SSE4.1 token")?;
    let fma = features.fma3().ok_or("no FMA token")?;
    let bmi1 = features.bmi1().ok_or("no BMI1 token")?;
    let bmi2 = features.bmi2().ok_or("no BMI2 token")?;
    if let Some(op) = alu_op(mnemonic) {
        match *ops {
            [R(w, dst), R(_, src)] => e.alu_rr(op, w, dst, src),
            [R(w, dst), M(_, mem)] => e.alu_rm(op, w, dst, mem),
            [M(Size::Byte, mem), I(value)] => e.alu_mi8(op, mem, imm::<u8>(value)?),
            [M(_, mem), R(w, src)] => e.alu_mr(op, w, mem, src),
            [R(w, dst), I(value)] => e.alu_ri(op, w, dst, imm(value)?),
            [M(size, mem), I(value)] => e.alu_mi(op, mem_width(size)?, mem, imm(value)?),
            _ => return Err("unmapped ALU form".into()),
        }
        return Ok(());
    }
    if let Some(op) = shift_op(mnemonic) {
        match *ops {
            [R(w, reg), R8(count)] if count == Gpr::RCX => e.shift_cl(op, w, reg),
            [R(w, reg), I(count)] => e.shift_ri(op, w, reg, imm(count)?),
            _ => return Err("unmapped shift form".into()),
        }
        return Ok(());
    }
    if let Some(op) = sse_op(mnemonic) {
        match *ops {
            [X(dst), X(src)] => e.sse_rr(op, dst, src),
            [X(dst), M(_, mem)] => e.sse_rm(op, dst, mem),
            _ => return Err("unmapped SSE form".into()),
        }
        return Ok(());
    }
    if let Some(op) = pd_op(mnemonic) {
        match *ops {
            [X(dst), X(src)] => e.pd_rr(op, dst, src),
            [X(dst), M(_, mem)] => e.pd_rm(op, dst, mem),
            _ => return Err("unmapped packed form".into()),
        }
        return Ok(());
    }
    if let Some(cc) = mnemonic.strip_prefix("set").and_then(cond_suffix) {
        let [R8(dst)] = *ops else {
            return Err("unmapped setcc form".into());
        };
        e.setcc(cc, dst);
        return Ok(());
    }
    if let Some(cc) = mnemonic.strip_prefix("cmov").and_then(cond_suffix) {
        match *ops {
            [R(w, dst), R(_, src)] => e.cmov_rr(cc, w, dst, src),
            [R(w, dst), M(_, mem)] => e.cmov_rm(cc, w, dst, mem),
            _ => return Err("unmapped cmov form".into()),
        }
        return Ok(());
    }
    if mnemonic != "jmp32"
        && let Some(cc) = mnemonic
            .strip_prefix('j')
            .and_then(|rest| rest.strip_suffix("32"))
            .and_then(cond_suffix)
    {
        let [End(disp)] = *ops else {
            return Err("unmapped jcc32 form".into());
        };
        let target = target_of(e, disp);
        return branch_result(e.jcc32(cc, target));
    }
    if let Some(cc) = mnemonic.strip_prefix('j').and_then(cond_suffix) {
        let [End(disp)] = *ops else {
            return Err("unmapped jcc form".into());
        };
        let target = target_of(e, disp);
        return branch_result(e.jcc(cc, target));
    }
    match (mnemonic, ops) {
        ("mov", &[R(w, dst), R(_, src)]) => e.mov_rr(w, dst, src),
        ("mov", &[R(w, dst), M(_, mem)]) => e.mov_rm(w, dst, mem),
        ("mov", &[M(Size::Byte, mem), R8(src)]) => e.mov_mr8(mem, src),
        ("mov", &[M(Size::Word, mem), R16(src)]) => e.mov_mr16(mem, src),
        ("mov", &[M(_, mem), R(w, src)]) => e.mov_mr(w, mem, src),
        ("mov", &[M(Size::Byte, mem), I(value)]) => e.mov_mi8(mem, imm(value)?),
        ("mov", &[M(Size::Word, mem), I(value)]) => e.mov_mi16(mem, imm(value)?),
        ("mov", &[M(size, mem), I(value)]) => e.mov_mi(mem_width(size)?, mem, imm(value)?),
        ("mov", &[R(Width::W32, dst), I(value)]) => e.mov_ri32(dst, imm(value)?),
        ("mov", &[R(Width::W64, dst), I(value)]) => e.mov_ri_sx(dst, imm(value)?),
        ("movabs", &[R(Width::W64, dst), I(value)]) => e.mov_ri64(dst, value as u64),
        ("lea", &[R(w, dst), M(Size::None, mem)]) => e.lea(w, dst, mem),
        ("movzx", &[R(w, dst), R8(src)]) => e.movzx_rr(w, dst, Ext::Byte, src),
        ("movzx", &[R(w, dst), R16(src)]) => e.movzx_rr(w, dst, Ext::Word, src),
        ("movzx", &[R(w, dst), M(Size::Byte, mem)]) => e.movzx_rm(w, dst, Ext::Byte, mem),
        ("movzx", &[R(w, dst), M(Size::Word, mem)]) => e.movzx_rm(w, dst, Ext::Word, mem),
        ("movsx", &[R(w, dst), R8(src)]) => e.movsx_rr(w, dst, Ext::Byte, src),
        ("movsx", &[R(w, dst), R16(src)]) => e.movsx_rr(w, dst, Ext::Word, src),
        ("movsx", &[R(w, dst), M(Size::Byte, mem)]) => e.movsx_rm(w, dst, Ext::Byte, mem),
        ("movsx", &[R(w, dst), M(Size::Word, mem)]) => e.movsx_rm(w, dst, Ext::Word, mem),
        ("movsxd", &[R(Width::W64, dst), R(Width::W32, src)]) => e.movsxd_rr(dst, src),
        ("movsxd", &[R(Width::W64, dst), M(Size::Dword, mem)]) => e.movsxd_rm(dst, mem),
        ("xchg", &[R(w, a), R(_, b)]) => e.xchg_rr(w, a, b),
        ("push", &[R(Width::W64, src)]) => e.push_r(src),
        ("push", &[I(value)]) => e.push_imm(imm(value)?),
        ("pop", &[R(Width::W64, dst)]) => e.pop_r(dst),
        ("test", &[R(w, a), R(_, b)]) => e.test_rr(w, a, b),
        ("test", &[M(Size::Byte, mem), I(value)]) => e.test_mi8(mem, imm(value)?),
        ("test", &[M(_, mem), R(w, src)]) => e.test_mr(w, mem, src),
        ("test", &[R(w, reg), I(value)]) => e.test_ri(w, reg, imm(value)?),
        ("test", &[M(size, mem), I(value)]) => e.test_mi(mem_width(size)?, mem, imm(value)?),
        ("not", &[R(w, reg)]) => e.not_r(w, reg),
        ("neg", &[R(w, reg)]) => e.neg_r(w, reg),
        ("mul", &[R(w, reg)]) => e.mul_r(w, reg),
        ("div", &[R(w, reg)]) => e.div_r(w, reg),
        ("idiv", &[R(w, reg)]) => e.idiv_r(w, reg),
        ("imul", &[R(w, dst), R(_, src)]) => e.imul_rr(w, dst, src),
        ("imul", &[R(w, dst), M(_, mem)]) => e.imul_rm(w, dst, mem),
        ("imul", &[R(w, dst), R(_, src), I(value)]) => e.imul_rri(w, dst, src, imm(value)?),
        ("imul", &[R(w, dst), M(_, mem), I(value)]) => e.imul_rmi(w, dst, mem, imm(value)?),
        ("cqo", &[]) => e.cqo(),
        ("cdq", &[]) => e.cdq(),
        ("bt", &[R(w, reg), I(bit)]) => e.bt_ri(w, reg, imm(bit)?),
        ("bt", &[R(w, reg), R(_, bit)]) => e.bt_rr(w, reg, bit),
        ("blsr", &[R(w, dst), R(_, src)]) => e.blsr(bmi1, w, dst, src),
        ("shlx", &[R(w, d), R(_, s), R(_, n)]) => e.shiftx_rrr(bmi2, ShiftX::Shl, w, d, s, n),
        ("shrx", &[R(w, d), R(_, s), R(_, n)]) => e.shiftx_rrr(bmi2, ShiftX::Shr, w, d, s, n),
        ("sarx", &[R(w, d), R(_, s), R(_, n)]) => e.shiftx_rrr(bmi2, ShiftX::Sar, w, d, s, n),
        ("bsf", &[R(w, dst), R(_, src)]) => e.bsf(w, dst, src),
        ("bsr", &[R(w, dst), R(_, src)]) => e.bsr(w, dst, src),
        ("jmp", &[End(disp)]) => {
            let target = target_of(e, disp);
            return branch_result(e.jmp(target));
        }
        ("jmp32", &[End(disp)]) => {
            let target = target_of(e, disp);
            return branch_result(e.jmp32(target));
        }
        ("call", &[End(disp)]) => {
            let target = target_of(e, disp);
            return branch_result(e.call(target));
        }
        ("jmp", &[R(Width::W64, reg)]) => e.jmp_r(reg),
        ("jmp", &[M(Size::Qword, mem)]) => e.jmp_m(mem),
        ("call", &[R(Width::W64, reg)]) => e.call_r(reg),
        ("call", &[M(Size::Qword, mem)]) => e.call_m(mem),
        ("ret", &[]) => e.ret(),
        ("int3", &[]) => e.int3(),
        ("ud2", &[]) => e.ud2(),
        ("nops", &[I(len)]) => e.nop(imm(len)?),
        ("movsd", &[X(dst), X(src)]) => e.movsd_rr(dst, src),
        ("movsd", &[X(dst), M(_, mem)]) => e.movsd_rm(dst, mem),
        ("movsd", &[M(_, mem), X(src)]) => e.movsd_mr(mem, src),
        ("movaps", &[X(dst), X(src)]) => e.movaps_rr(dst, src),
        ("pshufd", &[X(dst), X(src), I(lanes)]) => e.pshufd_rr(dst, src, imm(lanes)?),
        ("movq", &[X(dst), R(Width::W64, src)]) => e.movq_xr(dst, src),
        ("movq", &[R(Width::W64, dst), X(src)]) => e.movq_rx(dst, src),
        ("movd", &[X(dst), R(Width::W32, src)]) => e.movd_xr(dst, src),
        ("movd", &[R(Width::W32, dst), X(src)]) => e.movd_rx(dst, src),
        ("xorps", &[X(dst), X(src)]) => e.xorps_rr(dst, src),
        ("ucomisd", &[X(a), X(b)]) => e.ucomisd_rr(a, b),
        ("ucomisd", &[X(a), M(_, mem)]) => e.ucomisd_rm(a, mem),
        ("comisd", &[X(a), X(b)]) => e.comisd_rr(a, b),
        ("comisd", &[X(a), M(_, mem)]) => e.comisd_rm(a, mem),
        ("cvtsi2sd", &[X(dst), R(w, src)]) => e.cvtsi2sd_rr(w, dst, src),
        ("cvtsi2sd", &[X(dst), M(size, mem)]) => e.cvtsi2sd_rm(mem_width(size)?, dst, mem),
        ("cvttsd2si", &[R(w, dst), X(src)]) => e.cvttsd2si_rr(w, dst, src),
        ("cvttsd2si", &[R(w, dst), M(_, mem)]) => e.cvttsd2si_rm(w, dst, mem),
        ("cvtsd2si", &[R(w, dst), X(src)]) => e.cvtsd2si_rr(w, dst, src),
        ("cvtsd2si", &[R(w, dst), M(_, mem)]) => e.cvtsd2si_rm(w, dst, mem),
        ("vfmsub231sd", &[X(dst), X(a), X(b)]) => e.vfmsub231sd_rrr(fma, dst, a, b),
        ("roundsd", &[X(dst), X(src), I(mode)]) => e.roundsd_rr(sse41, dst, src, imm(mode)?),
        ("roundsd", &[X(dst), M(_, mem), I(mode)]) => e.roundsd_rm(sse41, dst, mem, imm(mode)?),
        _ => return Err("unmapped instruction form".into()),
    }
    Ok(())
}

const ORIGIN: u64 = 0x0000_7f00_1234_0000;

/// Encodes one golden line's instruction and returns the bytes.
fn encode(text: &str) -> Result<Vec<u8>, String> {
    let (mnemonic, rest) = text.split_once(' ').unwrap_or((text, ""));
    let ops = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split(", ")
            .map(parse_operand)
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut buf = [0u8; 64];
    let mut e = Emitter::new(&mut buf, ORIGIN);
    dispatch(&mut e, mnemonic, &ops)?;
    let code = e.code().to_vec();
    e.finish()
        .map_err(|error| format!("emitter error {error:?}"))?;
    Ok(code)
}

fn parse_hex(text: &str) -> Vec<u8> {
    text.split(' ')
        .map(|byte| u8::from_str_radix(byte, 16).expect("golden hex byte"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn every_golden_line_matches_the_system_assembler() {
    let dir = support::goldens("x64");
    let mut files: Vec<_> = fs::read_dir(&dir)
        .expect("golden directory")
        .map(|entry| entry.expect("golden entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .collect();
    files.sort();
    let mut lines = 0;
    let mut failures = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("golden file");
        for line in text.lines().filter(|line| !line.is_empty()) {
            lines += 1;
            let (instruction, expected) = line.split_once(" => ").expect("golden separator");
            let expected = parse_hex(expected);
            match encode(instruction) {
                Ok(actual) if actual == expected => {}
                Ok(actual) => failures.push(format!(
                    "{instruction}: emitted {} expected {}",
                    hex(&actual),
                    hex(&expected)
                )),
                Err(error) => failures.push(format!("{instruction}: {error}")),
            }
        }
    }
    assert!(lines >= 2000, "only {lines} golden lines");
    assert!(
        failures.is_empty(),
        "{} of {lines} golden lines failed:\n{}",
        failures.len(),
        failures
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn emission_runs_backwards_from_the_end_of_the_buffer() {
    let mut buf = [0u8; 16];
    let mut e = Emitter::new(&mut buf, 0x1000);
    e.ret();
    e.mov_rr(Width::W64, Gpr::RAX, Gpr::RCX);
    assert_eq!(e.pos(), 12);
    assert_eq!(e.addr(), 0x100c);
    assert_eq!(e.code(), &[0x48, 0x89, 0xc8, 0xc3]);
    assert_eq!(e.finish(), Ok(12));
}

#[test]
fn a_full_buffer_is_sticky_and_writes_nothing() {
    let mut buf = [0u8; 6];
    let mut e = Emitter::new(&mut buf, 0);
    e.ret();
    e.mov_ri64(Gpr::R9, u64::MAX);
    assert!(e.is_full());
    e.ret();
    assert_eq!(e.pos(), 5);
    assert_eq!(e.finish(), Err(EmitError::Full));
    assert_eq!(buf, [0, 0, 0, 0, 0, 0xc3]);
}

#[test]
fn constant_loads_pick_the_shortest_encoding() {
    let cases: [(u64, bool, Gpr, &[u8]); 9] = [
        (0, false, Gpr::RAX, &[0x31, 0xc0]),
        (0, false, Gpr::R9, &[0x45, 0x31, 0xc9]),
        (0, true, Gpr::RAX, &[0xb8, 0, 0, 0, 0]),
        (5, false, Gpr::R12, &[0x41, 0xbc, 5, 0, 0, 0]),
        (
            0xffff_ffff,
            false,
            Gpr::RCX,
            &[0xb9, 0xff, 0xff, 0xff, 0xff],
        ),
        (
            u64::MAX,
            false,
            Gpr::RDX,
            &[0x48, 0xc7, 0xc2, 0xff, 0xff, 0xff, 0xff],
        ),
        (
            0xffff_ffff_8000_0000,
            false,
            Gpr::R15,
            &[0x49, 0xc7, 0xc7, 0, 0, 0, 0x80],
        ),
        (
            0x1_0000_0000,
            false,
            Gpr::RAX,
            &[0x48, 0xb8, 0, 0, 0, 0, 1, 0, 0, 0],
        ),
        (
            0x7ff8_0000_0000_0000,
            true,
            Gpr::R11,
            &[0x49, 0xbb, 0, 0, 0, 0, 0, 0, 0xf8, 0x7f],
        ),
    ];
    for (value, keep_flags, dst, expected) in cases {
        let mut buf = [0u8; 16];
        let mut e = Emitter::new(&mut buf, 0);
        e.load_imm(dst, value, keep_flags);
        assert_eq!(
            e.code(),
            expected,
            "load_imm({dst:?}, {value:#x}, {keep_flags})"
        );
    }
}

#[test]
fn exit_stub_forms_have_fixed_sizes() {
    let mut buf = [0u8; 32];
    let mut e = Emitter::new(&mut buf, 0x10_0000);
    let handler = e.addr() + 0x40;
    e.jmp32(handler).expect("in range");
    e.push_i32(3);
    assert_eq!(e.code(), &[0x68, 3, 0, 0, 0, 0xe9, 0x40, 0, 0, 0]);
    e.data(&0x1122_3344_5566_7788_u64.to_le_bytes());
    e.jmp_m(Mem::rip(0));
    assert_eq!(&e.code()[..6], &[0xff, 0x25, 0, 0, 0, 0]);
    assert_eq!(e.code().len(), 24);
}

#[test]
fn fixups_resolve_forward_and_backward_targets() {
    let mut buf = [0u8; 32];
    let mut e = Emitter::new(&mut buf, 0x2000);
    e.ret();
    let after = e.addr();
    let jump = e.jcc32_fixup(Cond::Ne);
    let call = e.call_fixup();
    let loop_head = e.addr();
    e.fix(jump, loop_head).expect("backward fixup");
    e.fix(call, after).expect("forward fixup");
    let start = e.pos();
    let code = e.code().to_vec();
    assert_eq!(code[..5], [0xe8, 6, 0, 0, 0]);
    assert_eq!(code[5..11], [0x0f, 0x85, 0xf5, 0xff, 0xff, 0xff]);
    let origin = 0x2000 + start as u64;
    assert_eq!(branch_target(&code, origin, 0), Ok(after));
    assert_eq!(branch_target(&code, origin, 5), Ok(loop_head));
}

#[test]
fn retargeting_checks_branch_kind_bounds_and_range() {
    let origin = 0x4000_0000;
    let mut buf = [0u8; 32];
    let mut e = Emitter::new(&mut buf, origin);
    e.ret();
    let here = e.addr();
    e.jmp(here).expect("short jump");
    e.jcc32(Cond::E, here).expect("long jcc");
    e.jmp32(here).expect("long jmp");
    e.call(here).expect("call");
    let start = e.pos();
    let mut code = e.code().to_vec();
    let base = origin + start as u64;
    // call at 0, jmp32 at 5, jcc32 at 10, jmp rel8 at 16, ret at 18.
    for at in [0, 5, 10, 16] {
        assert_eq!(branch_target(&code, base, at), Ok(here));
    }
    let far = base + 0x7000_0000;
    for at in [0, 5, 10] {
        retarget(&mut code, base, at, far).expect("rel32 retarget");
        assert_eq!(branch_target(&code, base, at), Ok(far));
    }
    assert_eq!(
        retarget(&mut code, base, 16, far),
        Err(PatchError::OutOfRange)
    );
    assert_eq!(branch_target(&code, base, 16), Ok(here));
    retarget(&mut code, base, 16, base).expect("rel8 back to the start");
    assert_eq!(code[16..18], [0xeb, 0xee]);
    assert_eq!(
        retarget(&mut code, base, 0, base + (1 << 33)),
        Err(PatchError::OutOfRange)
    );
    assert_eq!(
        retarget(&mut code, base, 18, base),
        Err(PatchError::NotBranch)
    );
    assert_eq!(
        retarget(&mut code, base, 19, base),
        Err(PatchError::OutOfBounds)
    );
    assert_eq!(
        retarget(&mut code[..8], base, 5, base),
        Err(PatchError::OutOfBounds)
    );
}

#[test]
fn branches_report_out_of_range_targets() {
    let mut buf = [0u8; 16];
    let mut e = Emitter::new(&mut buf, 0x1_0000_0000);
    assert_eq!(e.jmp(0x10), Err(EmitError::OutOfRange));
    assert_eq!(e.jcc(Cond::B, 0x10), Err(EmitError::OutOfRange));
    assert_eq!(e.call(0x5_0000_0000), Err(EmitError::OutOfRange));
    assert_eq!(e.pos(), 16);
    assert!(e.rip(0x10).is_none());
    let target = e.addr() + 0x100;
    let mem = e.rip(target).expect("near");
    e.mov_rm(Width::W64, Gpr::RAX, mem);
    assert_eq!(e.code(), &[0x48, 0x8b, 0x05, 0, 1, 0, 0]);
}

#[test]
fn full_forms_preserve_byte_register_identity_and_address_attributes() {
    use isa::x64::{Address, ByteReg, HighByteWithRex, Moffs, RegMem, Sreg, Ymm, forms};

    let mut buf = [0_u8; 64];
    let mut e = Emitter::new(&mut buf, 0);
    assert_eq!(
        forms::mov_r8_rm8(&mut e, ByteReg::AH, RegMem::Reg(ByteReg::low(Gpr::RSP))),
        Err(HighByteWithRex)
    );
    assert_eq!(
        forms::mov_r8_rm8(&mut e, ByteReg::BH, RegMem::Mem(Mem::base(Gpr::R13, 0))),
        Err(HighByteWithRex)
    );
    assert!(e.code().is_empty());
    forms::mov_r8_rm8(&mut e, ByteReg::AH, RegMem::Reg(ByteReg::BH)).unwrap();
    assert_eq!(e.code(), &[0x8a, 0xe7]);

    // Two-byte VEX, extended destination, addr32 and an FS-based indexed load.
    let cpu = CpuFeatures {
        avx: true,
        ..CpuFeatures::BASELINE
    };
    let (dst, lhs) = (Ymm::new(9).unwrap(), Ymm::new(2).unwrap());
    let mem = Mem::indexed(Gpr::RAX, Gpr::RCX, Scale::S4, 8)
        .unwrap()
        .addr32()
        .segment(Sreg::FS);
    forms::vaddps_ymm_ymm_ymmm256(&mut e, cpu.avx().unwrap(), dst, lhs, RegMem::Mem(mem));
    assert_eq!(
        &e.code()[..8],
        &[0x64, 0x67, 0xc5, 0x6c, 0x58, 0x4c, 0x88, 0x08]
    );

    forms::mov_rax_moffs64(&mut e, Moffs::new32(0x1234_5678).segment(Sreg::GS));
    assert_eq!(
        &e.code()[..8],
        &[0x65, 0x67, 0x48, 0xa1, 0x78, 0x56, 0x34, 0x12]
    );
    forms::rep_movsq_m64_m64(&mut e, Address::DEFAULT.addr32());
    assert_eq!(&e.code()[..4], &[0x67, 0xf3, 0x48, 0xa5]);
}

#[test]
fn memory_operands_reject_rsp_as_index() {
    assert!(Mem::indexed(Gpr::RAX, Gpr::RSP, Scale::S1, 0).is_none());
    assert!(Mem::index_only(Gpr::RSP, Scale::S8, 0).is_none());
    assert!(Mem::indexed(Gpr::RSP, Gpr::R12, Scale::S8, 0).is_some());
}

#[test]
fn conditions_invert_and_fp_compares_handle_unordered() {
    for cond in Cond::ALL {
        assert_eq!(cond.invert().invert(), cond);
        assert_ne!(cond.invert(), cond);
    }
    assert_eq!(Cond::E.invert(), Cond::Ne);
    assert_eq!(Cond::L.invert(), Cond::Ge);
    let lt = fp_branch(FpCmp::Lt);
    assert!(lt.swap && lt.cond == Cond::A && lt.parity == Parity::Ignore);
    let ge = fp_branch(FpCmp::Ge);
    assert!(!ge.swap && ge.cond == Cond::Ae && ge.parity == Parity::Ignore);
    assert_eq!(fp_branch(FpCmp::Eq).parity, Parity::False);
    assert_eq!(fp_branch(FpCmp::Ne).parity, Parity::True);
}

#[test]
fn single_precision_and_bit_count_forms_match_the_system_assembler() {
    let features = CpuFeatures {
        sse4_1: true,
        bmi1: true,
        popcnt: true,
        lzcnt: true,
        ..CpuFeatures::BASELINE
    };
    let sse41 = features.sse41().expect("SSE4.1 token");
    let bmi1 = features.bmi1().expect("BMI1 token");
    let popcnt = features.popcnt().expect("POPCNT token");
    let lzcnt = features.lzcnt().expect("LZCNT token");
    type EmitCase<'a> = (&'a dyn Fn(&mut Emitter), &'a [u8]);
    // Bytes from `clang -masm=intel` (see the matching cases in `disasm_x64.rs`).
    let cases: &[EmitCase<'_>] = &[
        (
            &|e: &mut Emitter| e.movss_rr(Xmm::XMM1, Xmm::XMM9),
            &[0xf3, 0x41, 0x0f, 0x10, 0xc9],
        ),
        (
            &|e: &mut Emitter| e.movss_rm(Xmm::XMM10, Mem::base(Gpr::RAX, 8)),
            &[0xf3, 0x44, 0x0f, 0x10, 0x50, 0x08],
        ),
        (
            &|e: &mut Emitter| {
                e.movss_mr(
                    Mem::indexed(Gpr::R12, Gpr::RCX, Scale::S4, -16).expect("mem"),
                    Xmm::XMM3,
                );
            },
            &[0xf3, 0x41, 0x0f, 0x11, 0x5c, 0x8c, 0xf0],
        ),
        (
            &|e: &mut Emitter| e.ss_rr(SseOp::Add, Xmm::XMM0, Xmm::XMM1),
            &[0xf3, 0x0f, 0x58, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.ss_rr(SseOp::Sub, Xmm::XMM8, Xmm::XMM15),
            &[0xf3, 0x45, 0x0f, 0x5c, 0xc7],
        ),
        (
            &|e: &mut Emitter| e.ss_rm(SseOp::Mul, Xmm::XMM2, Mem::rip(64)),
            &[0xf3, 0x0f, 0x59, 0x15, 0x40, 0x00, 0x00, 0x00],
        ),
        (
            &|e: &mut Emitter| e.ss_rr(SseOp::Div, Xmm::XMM5, Xmm::XMM6),
            &[0xf3, 0x0f, 0x5e, 0xee],
        ),
        (
            &|e: &mut Emitter| e.ss_rr(SseOp::Sqrt, Xmm::XMM11, Xmm::XMM4),
            &[0xf3, 0x44, 0x0f, 0x51, 0xdc],
        ),
        (
            &|e: &mut Emitter| e.ss_rm(SseOp::Min, Xmm::XMM1, Mem::base(Gpr::R13, 0)),
            &[0xf3, 0x41, 0x0f, 0x5d, 0x4d, 0x00],
        ),
        (
            &|e: &mut Emitter| e.ss_rr(SseOp::Max, Xmm::XMM14, Xmm::XMM2),
            &[0xf3, 0x44, 0x0f, 0x5f, 0xf2],
        ),
        (
            &|e: &mut Emitter| e.ps_rr(PsOp::And, Xmm::XMM0, Xmm::XMM1),
            &[0x0f, 0x54, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.ps_rm(PsOp::Andn, Xmm::XMM9, Mem::base(Gpr::RAX, 0)),
            &[0x44, 0x0f, 0x55, 0x08],
        ),
        (
            &|e: &mut Emitter| e.ps_rr(PsOp::Or, Xmm::XMM2, Xmm::XMM12),
            &[0x41, 0x0f, 0x56, 0xd4],
        ),
        (
            &|e: &mut Emitter| e.ps_rm(PsOp::Xor, Xmm::XMM13, Mem::rip(32)),
            &[0x44, 0x0f, 0x57, 0x2d, 0x20, 0x00, 0x00, 0x00],
        ),
        (
            &|e: &mut Emitter| e.ucomiss_rr(Xmm::XMM0, Xmm::XMM9),
            &[0x41, 0x0f, 0x2e, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.ucomiss_rm(Xmm::XMM12, Mem::base(Gpr::RSP, 8)),
            &[0x44, 0x0f, 0x2e, 0x64, 0x24, 0x08],
        ),
        (
            &|e: &mut Emitter| e.comiss_rr(Xmm::XMM3, Xmm::XMM4),
            &[0x0f, 0x2f, 0xdc],
        ),
        (
            &|e: &mut Emitter| e.cvtss2sd_rr(Xmm::XMM1, Xmm::XMM10),
            &[0xf3, 0x41, 0x0f, 0x5a, 0xca],
        ),
        (
            &|e: &mut Emitter| e.cvtsd2ss_rr(Xmm::XMM11, Xmm::XMM2),
            &[0xf2, 0x44, 0x0f, 0x5a, 0xda],
        ),
        (
            &|e: &mut Emitter| e.cvtsi2ss_rr(Width::W32, Xmm::XMM0, Gpr::RAX),
            &[0xf3, 0x0f, 0x2a, 0xc0],
        ),
        (
            &|e: &mut Emitter| e.cvtsi2ss_rr(Width::W64, Xmm::XMM9, Gpr::R10),
            &[0xf3, 0x4d, 0x0f, 0x2a, 0xca],
        ),
        (
            &|e: &mut Emitter| e.cvtsi2ss_rm(Width::W32, Xmm::XMM2, Mem::base(Gpr::RBX, 0)),
            &[0xf3, 0x0f, 0x2a, 0x13],
        ),
        (
            &|e: &mut Emitter| e.cvtsi2ss_rm(Width::W64, Xmm::XMM3, Mem::base(Gpr::R8, 16)),
            &[0xf3, 0x49, 0x0f, 0x2a, 0x58, 0x10],
        ),
        (
            &|e: &mut Emitter| e.cvttss2si_rr(Width::W32, Gpr::RAX, Xmm::XMM1),
            &[0xf3, 0x0f, 0x2c, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.cvttss2si_rr(Width::W64, Gpr::R9, Xmm::XMM15),
            &[0xf3, 0x4d, 0x0f, 0x2c, 0xcf],
        ),
        (
            &|e: &mut Emitter| e.cvttss2si_rm(Width::W32, Gpr::RCX, Mem::base(Gpr::RDX, 0)),
            &[0xf3, 0x0f, 0x2c, 0x0a],
        ),
        (
            &|e: &mut Emitter| e.cvttss2si_rm(Width::W64, Gpr::R11, Mem::base(Gpr::RBP, -8)),
            &[0xf3, 0x4c, 0x0f, 0x2c, 0x5d, 0xf8],
        ),
        (
            &|e: &mut Emitter| e.cvtss2si_rr(Width::W32, Gpr::RDX, Xmm::XMM8),
            &[0xf3, 0x41, 0x0f, 0x2d, 0xd0],
        ),
        (
            &|e: &mut Emitter| e.cvtss2si_rr(Width::W64, Gpr::RAX, Xmm::XMM0),
            &[0xf3, 0x48, 0x0f, 0x2d, 0xc0],
        ),
        (
            &|e: &mut Emitter| e.cvtss2si_rm(Width::W32, Gpr::R14, Mem::base(Gpr::RSI, 0)),
            &[0xf3, 0x44, 0x0f, 0x2d, 0x36],
        ),
        (
            &|e: &mut Emitter| {
                e.cvtss2si_rm(
                    Width::W64,
                    Gpr::RDI,
                    Mem::indexed(Gpr::R15, Gpr::RAX, Scale::S2, 0).expect("mem"),
                );
            },
            &[0xf3, 0x49, 0x0f, 0x2d, 0x3c, 0x47],
        ),
        (
            &|e: &mut Emitter| e.roundss_rr(sse41, Xmm::XMM0, Xmm::XMM1, 9),
            &[0x66, 0x0f, 0x3a, 0x0a, 0xc1, 0x09],
        ),
        (
            &|e: &mut Emitter| e.roundss_rr(sse41, Xmm::XMM10, Xmm::XMM11, 11),
            &[0x66, 0x45, 0x0f, 0x3a, 0x0a, 0xd3, 0x0b],
        ),
        (
            &|e: &mut Emitter| e.roundss_rm(sse41, Xmm::XMM2, Mem::base(Gpr::RAX, 4), 10),
            &[0x66, 0x0f, 0x3a, 0x0a, 0x50, 0x04, 0x0a],
        ),
        (
            &|e: &mut Emitter| e.popcnt_rr(popcnt, Width::W32, Gpr::RAX, Gpr::RCX),
            &[0xf3, 0x0f, 0xb8, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.popcnt_rr(popcnt, Width::W64, Gpr::R8, Gpr::R15),
            &[0xf3, 0x4d, 0x0f, 0xb8, 0xc7],
        ),
        (
            &|e: &mut Emitter| e.popcnt_rr(popcnt, Width::W64, Gpr::RAX, Gpr::R9),
            &[0xf3, 0x49, 0x0f, 0xb8, 0xc1],
        ),
        (
            &|e: &mut Emitter| e.lzcnt_rr(lzcnt, Width::W32, Gpr::RBX, Gpr::R10),
            &[0xf3, 0x41, 0x0f, 0xbd, 0xda],
        ),
        (
            &|e: &mut Emitter| e.lzcnt_rr(lzcnt, Width::W64, Gpr::R11, Gpr::RDX),
            &[0xf3, 0x4c, 0x0f, 0xbd, 0xda],
        ),
        (
            &|e: &mut Emitter| e.tzcnt_rr(bmi1, Width::W32, Gpr::RSI, Gpr::RDI),
            &[0xf3, 0x0f, 0xbc, 0xf7],
        ),
        (
            &|e: &mut Emitter| e.tzcnt_rr(bmi1, Width::W64, Gpr::R12, Gpr::R13),
            &[0xf3, 0x4d, 0x0f, 0xbc, 0xe5],
        ),
    ];
    for (index, (emit, expected)) in cases.iter().enumerate() {
        let mut buf = [0u8; 16];
        let mut e = Emitter::new(&mut buf, ORIGIN);
        emit(&mut e);
        assert_eq!(e.code(), *expected, "case {index}");
        assert!(e.finish().is_ok(), "case {index}");
    }
}

#[test]
fn bit_count_tokens_follow_the_feature_flags() {
    assert!(CpuFeatures::BASELINE.sse41().is_none());
    assert!(CpuFeatures::BASELINE.avx().is_none());
    assert!(CpuFeatures::BASELINE.bmi1().is_none());
    assert!(CpuFeatures::BASELINE.bmi2().is_none());
    assert!(
        CpuFeatures {
            fma: true,
            ..CpuFeatures::BASELINE
        }
        .fma3()
        .is_none()
    );
    assert!(CpuFeatures::BASELINE.popcnt().is_none());
    assert!(CpuFeatures::BASELINE.lzcnt().is_none());
    let features = CpuFeatures {
        popcnt: true,
        lzcnt: true,
        ..CpuFeatures::BASELINE
    };
    assert!(features.popcnt().is_some());
    assert!(features.lzcnt().is_some());
}
