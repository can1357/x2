#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["iced-x86==1.21.0"]
# ///
"""Regenerate Rust instruction forms, decoder tables and encoder fixtures (not a build step).

Instruction metadata: iced-x86 1.21.0, https://github.com/icedland/iced (MIT).
Read the published OpCodeInfo API, not private generator formats or mnemonic patterns.
Every variable operand must have both an encoding role and an oracle sample.
"""
from collections import Counter
from pathlib import Path
import re

from iced_x86 import (Code, CpuidFeature, Encoder, EncodingKind, Instruction, MandatoryPrefix,
                      OpCodeInfo, OpCodeOperandKind, OpKind, Register)

ROOT = Path(__file__).resolve().parent
BASE = set("INTEL8086 INTEL186 INTEL286 INTEL386 INTEL486 X64 CMOV CPUID CX8 TSC MSR SYSCALL SEP FXSR MMX SSE SSE2 CLFSH MULTIBYTENOP PAUSE".split())
CAP = dict(SSE3="Sse41", SSSE3="Sse41", SSE4_1="Sse41", AVX="Avx", FMA="Fma", BMI1="Bmi1", BMI2="Bmi2", POPCNT="Popcnt", LZCNT="Lzcnt")
IMPLICIT = set("AL AX EAX RAX CL DX FS GS ES_RDI SEG_RSI SEG_RDI SEG_RBX_AL IMM8_CONST_1".split())
CLASSES = dict(R8="ByteReg", R16="Gpr", R32="Gpr", R64="Gpr", XMM="Xmm", YMM="Ymm", MM="Mm", SEG="Sreg", CR="Cr", DR="Dr")

def enum_names(module):
    return {v: k for k, v in vars(module).items() if k.isupper() and isinstance(v, int)}

KINDS, FEATURES = enum_names(OpCodeOperandKind), enum_names(CpuidFeature)

def literal(data):
    return "&[" + ", ".join(f"0x{x:02x}" for x in data) + "]"

def sample_reg(kind, i):
    # Distinct registers across dissimilar encoded roles, including extensions of each field.
    n = [9, 12, 14, 10][i]
    if kind in ("XMM", "YMM"):
        return getattr(Register, f"{kind}{n}"), f"{CLASSES[kind]}::new({n}).unwrap()"
    if kind.startswith('R'):
        suffix = dict(R8="L", R16="W", R32="D", R64="")[kind]
        arg = f"Gpr::R{n}"
        if kind == "R8": arg = f"ByteReg::low({arg})"
        return getattr(Register, f"R{n}{suffix}"), arg
    reg, n = {"MM": (f"MM{i+1}", i+1), "SEG": ("FS",4), "CR": ("CR8",8), "DR": ("DR7",7)}[kind]
    return getattr(Register, reg), f"{CLASSES[kind]}::new({n}).unwrap()"

def role(kind):
    m = re.fullmatch(r"(R8|R16|R32|R64|XMM|YMM|MM|SEG|CR|DR)_(REG|RM|OR_MEM|OPCODE|VVVV|IS4)", kind)
    return m.groups() if m else (None, None)

def imm_type(kind):
    if kind == 'MEM_OFFS': return 'u64'
    if kind.startswith('BR'): return 'i' + str(8 * int(kind.split('_')[1]))
    m = re.fullmatch(r'IMM(8|16|32|64)(SEX(16|32|64))?', kind)
    if m: return ('i' if m[2] else 'u') + m[1]
    raise ValueError(kind)

def oracle(o, kinds, memory, extra):
    ins = Instruction(); ins.code = o.code
    ins.has_lock_prefix = extra == 'lock'
    ins.has_rep_prefix = extra == 'rep'
    ins.has_repne_prefix = extra == 'repne'
    args = []
    for i, k in enumerate(kinds):
        cls, field = role(k)
        if k == 'MEM' or (field == 'OR_MEM' and memory):
            ins.set_op_kind(i, OpKind.MEMORY)
            ins.memory_base = Register.R13; ins.memory_index = Register.R12
            ins.memory_index_scale = 4; ins.memory_displacement = 0x82; ins.memory_displ_size = 8
            args.append('mem' if k == 'MEM' or extra == 'lock' else 'RegMem::Mem(mem)')
        elif cls:
            register, arg = sample_reg(cls, i); ins.set_op_register(i, register)
            args.append(f'RegMem::Reg({arg})' if field == 'OR_MEM' else arg)
        elif k == 'MEM_OFFS':
            ins.set_op_kind(i, OpKind.MEMORY); ins.memory_displ_size = 8; ins.memory_displacement = 0x123456789a
            args.append('Moffs::new(0x123456789a)')
        elif k.startswith('BR'):
            width = k[2:4]; ins.set_op_kind(i, getattr(OpKind, 'NEAR_BRANCH' + width)); setattr(ins,'near_branch'+width,0x50)
            args.append(None)
        elif k in ('ES_RDI','SEG_RDI','SEG_RSI'):
            ins.set_op_kind(i, getattr(OpKind, {'ES_RDI':'MEMORY_ESRDI','SEG_RDI':'MEMORY_SEG_RDI','SEG_RSI':'MEMORY_SEG_RSI'}[k]))
        elif k == 'SEG_RBX_AL':
            ins.set_op_kind(i, OpKind.MEMORY); ins.memory_base = Register.RBX; ins.memory_index = Register.AL
        elif k == 'IMM8_CONST_1':
            ins.set_op_kind(i, OpKind.IMMEDIATE8); ins.immediate8 = 1
        elif k in IMPLICIT:
            ins.set_op_register(i, getattr(Register, k))
        elif k.startswith('IMM'):
            name = k.replace('IMM','IMMEDIATE').replace('SEX','TO')
            if i == 1 and kinds[0] == 'IMM16': name += '_2ND'
            ins.set_op_kind(i, getattr(OpKind, name)); ins.set_immediate_u32(i, 0x35); args.append('0x35')
        else: raise ValueError(k)
    if set(kinds) & {'ES_RDI', 'SEG_RDI', 'SEG_RSI', 'SEG_RBX_AL'}:
        args.insert(0, 'Address::DEFAULT')
    enc = Encoder(64); enc.encode(ins, 0); data = enc.take_buffer()
    return [str(0x50 - len(data)) if x is None else x for x in args], data

HEADER = '''//! Complete, fixed-signature x86-64 instruction forms, in Intel operand order.
//! Generated by `generate.py` from the MIT-licensed iced-x86 1.21.0 opcode database.
//! Copyright (C) 2018-present iced project and contributors. See `ICED-LICENSE`.
//! The function name identifies the exact encoding (including width and immediate size).
//! Implicit operands are named in the form and not passed. Branch operands are signed
//! displacements from the end of the instruction. `lock_`, `rep_`, and `repne_` variants
//! accept only operands valid for that prefix. Optional ISA forms require a capability.
//!
//! Selection: every real instruction in iced with `mode64 && intel_decoder64` and
//! all of its CPUID flags in `INTEL8086/186/286/386/486`, `X64`, `CMOV`, `CPUID`, `CX8`,
//! `TSC`, `MSR`, `SYSCALL`, `SEP`, `FXSR`, `MMX`, `CLFSH`, `MULTIBYTENOP`, `PAUSE`,
//! `SSE`, `SSE2`, `SSE3`, `SSSE3`, `SSE4_1`, `AVX`, `FMA`, `BMI1`, `BMI2`, `POPCNT`
//! and `LZCNT`. Includes MMX-operand forms. No x87, AMD-specific long-mode overrides,
//! SSE4.2, AVX2, AVX-512, or extensions outside that predicate.
//!
//! [`Mem::addr32`] and [`Mem::segment`] specify address-size and segment overrides.
//! Implicit string addresses take [`Address`]; absolute MOV offsets take [`Moffs`].
//! [`RegMem`] chooses register vs memory; [`ByteReg`] distinguishes AH from SPL.
//! Widths and immediate sizes are encoded in the name. Rust argument types distinguish
//! GPR/MMX/XMM/YMM/segment/control/debug registers and signed vs unsigned immediates.
use super::{codec::*, *};

macro_rules! form {
    ($doc:literal, $name:ident($($arg:ident: $ty:ty),*), $s:ident, $body:block) => {
        #[doc = $doc]
        #[inline]
        pub const fn $name(e: &mut Emitter<'_>, $($arg: $ty),*) {
            let mut $s = Insn::new();
            $body
            e.put(&$s);
        }
    };
    ($doc:literal, checked $name:ident($($arg:ident: $ty:ty),*), $s:ident, $body:block) => {
        #[doc = $doc]
        ///
        /// # Errors
        /// A high-byte register cannot be used with a REX prefix.
        #[inline]
        pub const fn $name(e: &mut Emitter<'_>, $($arg: $ty),*) -> Result<(), HighByteWithRex> {
            let mut $s = Insn::new();
            $body
            e.put(&$s);
            Ok(())
        }
    };
}
'''
TEST_HEADER = '''// Generated by generate.py. Expected bytes come from iced's independent Encoder.
use super::{forms::*, *};
use crate::x64::CpuFeatures;

macro_rules! case {
    ($name:ident($($arg:expr),*), $bytes:expr) => {{
        let mut buf = [0; 15];
        let mut emitter = Emitter::new(&mut buf, 0);
        #[allow(clippy::let_unit_value)]
        let _ = $name(&mut emitter, $($arg),*);
        assert_eq!(emitter.code(), $bytes, "{}", stringify!($name));
        let decoded = crate::x64::decode($bytes, 0);
        assert_eq!(decoded.len, $bytes.len(), "{}: {}", stringify!($name), decoded.text);
        assert!(!decoded.text.starts_with(".byte"), "{}: {}", stringify!($name), decoded.text);
    }};
}
'''

def selected_forms():
    """The encoder and decoder have exactly one instruction-profile predicate."""
    for code, name in enum_names(Code).items():
        o = OpCodeInfo(code); ins = Instruction(); ins.code = code
        fs = {FEATURES[k] for k in ins.cpuid_features()}
        if not (o.is_instruction and o.mode64 and o.intel_decoder64 and fs <= BASE | CAP.keys()): continue
        assert fs and o.encoding in (EncodingKind.LEGACY,EncodingKind.VEX) and not o.is_rm_group, name
        yield name, o, fs

def generate():
    from generate_decoder import generate_decoder

    profile = list(selected_forms())
    generate_decoder(ROOT / 'decode' / 'data.rs', profile, KINDS)
    out, tests, families = [HEADER], [], Counter()
    for name, o, fs in profile:
        families.update(fs)
        tokens = sorted({CAP[f] for f in fs if f in CAP})
        kinds = [KINDS[x] for x in o.op_kinds()]
        for extra in [''] + [p for p in ('rep', 'repne', 'lock') if getattr(o,'can_use_'+p+'_prefix')]:
            fn = (extra+'_' if extra else '') + name.lower().removeprefix('vex_')
            params = [f'_{t.lower()}: {t}' for t in tokens]
            prefix, tail, head = [], [], []
            if set(kinds) & {'ES_RDI', 'SEG_RDI', 'SEG_RSI', 'SEG_RBX_AL'}:
                params.append('address: Address')
                head.append('s.address(address);')
            if extra == 'lock': prefix.append(0xf0)
            if o.operand_size == 16: prefix.append(0x66)
            if o.address_size == 32: prefix.append(0x67)
            if extra in ('rep', 'repne'): prefix.append(0xf3 if extra == 'rep' else 0xf2)
            mand = {MandatoryPrefix.NONE:0,MandatoryPrefix.PNP:0,MandatoryPrefix.P66:0x66,MandatoryPrefix.PF3:0xf3,MandatoryPrefix.PF2:0xf2}[o.mandatory_prefix]
            if o.encoding == EncodingKind.LEGACY and mand and mand not in prefix: prefix.append(mand)
            reg, rm, v = str(max(0,o.group_index)), 'Rm::None', '0'
            checked = False
            for i,k in enumerate(kinds):
                if k in IMPLICIT: continue
                a = 'abcd'[i]; cls, field = role(k)
                if k == 'MEM_OFFS':
                    ty = 'Moffs'; head.append(f's.address({a}.address);'); tail.append(f'{a}.write(&mut s);')
                elif k == 'MEM' or (extra == 'lock' and field == 'OR_MEM'):
                    ty='Mem'; rm=f'Rm::Mem({a})'
                elif cls:
                    ty = CLASSES[cls]; checked |= ty=='ByteReg'
                    if field == 'OR_MEM': ty = 'RegMem<'+ty+'>'; rm=f'{a}.rm()'
                    elif field == 'REG': reg=a+'.0'
                    elif field == 'VVVV': v=a+'.0'
                    elif field == 'IS4': tail.append(f's.byte({a}.0 << 4);')
                    else: rm=f'Rm::{dict(RM="Reg",OPCODE="Opcode")[field]}({a}.0)'
                else:
                    ty=imm_type(k); tail.append(f's.bytes(&{a}.to_le_bytes());')
                params.append(f'{a}: {ty}')
            if o.encoding == EncodingKind.VEX:
                assert not prefix and o.table in (1,2,3) and o.op_code_len == 1, name
                pp = {0:0,0x66:1,0xf3:2,0xf2:3}[mand]
                op = f's.vex({o.table}, 0x{(o.w<<7|o.l<<2|pp):02x}, 0x{o.op_code:02x}, {reg}, {rm}, {v});'
            else:
                opcode = [[],[0xf],[0xf,0x38],[0xf,0x3a]][o.table] + list(o.op_code.to_bytes(o.op_code_len, 'big'))
                w = str(o.operand_size == 64 and not (o.default_op_size64 or o.force_op_size64)).lower()
                op = f's.legacy({literal(prefix)}, {w}, {literal(opcode)}, {reg}, {rm})'
                op = ('if !'+op+' { return Err(HighByteWithRex); }') if checked else op+';'
            doc = (extra.upper()+' ' if extra else '') + o.instruction_string
            out.append(f'form!("`{doc}`", {"checked " if checked else ""}{fn}({", ".join(params)}), s, {{ {" ".join(head+[op]+tail)} }});')
            for memory in ([True] if extra=='lock' else [False,True] if any(role(k)[1]=='OR_MEM' for k in kinds) else [False]):
                try: args, data = oracle(o, kinds, memory, extra)
                except Exception as exc: raise ValueError((name,kinds,memory,extra)) from exc
                args = [t.lower() for t in tokens] + args
                tests.append(f'    case!({fn}({", ".join(args)}), {literal(data)});')
    # Fail if a changed database silently stops selecting a target extension.
    assert all(families[k] > 0 for k in CAP), families
    assert families['AVX']==390 and families['FMA']==96 and families['SSE4_1']==53, families
    (ROOT/'forms.rs').write_text('\n'.join(out)+'\n')
    chunks = [TEST_HEADER]
    for n in range(0,len(tests),60):
        cases=tests[n:n+60]; text='\n'.join(cases)
        chunks.append(f'#[test]\nfn forms_{n}() {{')
        if 'mem)' in text or '(mem,' in text or ', mem,' in text: chunks.append('    let mem = Mem::indexed(Gpr::R13, Gpr::R12, Scale::S4, 0x82).unwrap();')
        methods=dict(sse41='sse41',avx='avx',fma='fma3',bmi1='bmi1',bmi2='bmi2',popcnt='popcnt',lzcnt='lzcnt')
        used = [t for t in methods if '('+t+',' in text or '('+t+')' in text]
        if used:
            chunks.append('    let cpu = CpuFeatures { avx: true, fma: true, sse4_1: true, bmi1: true, bmi2: true, popcnt: true, lzcnt: true };')
            chunks.extend(f'    let {t} = cpu.{methods[t]}().unwrap();' for t in used)
        chunks += [text, '}\n']
    (ROOT/'oracle.rs').write_text('\n'.join(chunks))

if __name__ == '__main__': generate()
