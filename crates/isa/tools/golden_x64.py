#!/usr/bin/env python3
"""Generate the x86-64 encoder goldens from the system assembler.

Every case is one instruction in Intel syntax. The script assembles all cases with
`clang -c -target x86_64-apple-macos -masm=intel`, reads each instruction's bytes back from the
Mach-O object, and writes
`crates/isa/tests/goldens/x64/<group>.txt` with lines `<instruction> => <hex bytes>`.

Branch cases use a displacement relative to the end of the branch, written `end+N`/`end-N`
(`jmp end+128`); `jmp32`, `jcc32` (for example `je32`) force the rel32 form (`{disp32}` in the
assembler source). `nops N` is `.nops N`. All other lines are the exact assembler input.

Run from anywhere: `python3 crates/isa/tools/golden_x64.py`.
"""

import os
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "tests", "goldens", "x64")

R64 = ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi",
       "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"]
R32 = ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi",
       "r8d", "r9d", "r10d", "r11d", "r12d", "r13d", "r14d", "r15d"]
R16 = ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di",
       "r8w", "r9w", "r10w", "r11w", "r12w", "r13w", "r14w", "r15w"]
R8 = ["al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil",
      "r8b", "r9b", "r10b", "r11b", "r12b", "r13b", "r14b", "r15b"]
XMM = ["xmm%d" % i for i in range(16)]
CONDS = ["o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g"]
ALU = ["add", "or", "adc", "sbb", "and", "sub", "xor", "cmp"]
SHIFTS = ["rol", "ror", "shl", "shr", "sar"]
DISPS = [0, 1, 127, 128, -128, -129, 0x12345678, -0x80000000]
IMM32 = [0, 1, 127, 128, -128, -129, 255, 256, 32767, -32768, 0x7FFFFFFF, -0x80000000]
REGS_SAMPLE = [0, 1, 4, 5, 7, 8, 12, 13, 15]

WIDTHS = [(R64, "qword"), (R32, "dword")]


def addr(base=None, index=None, scale=1, disp=0, rip=False):
    parts = []
    if rip:
        parts.append("rip")
    if base is not None:
        parts.append(R64[base])
    if index is not None:
        parts.append("%d*%s" % (scale, R64[index]))
    text = " + ".join(parts)
    if not parts:
        return "[%d]" % disp
    if disp > 0:
        text += " + %d" % disp
    elif disp < 0:
        text += " - %d" % -disp
    return "[%s]" % text


def full_mems():
    """Every base register at every displacement, every index register, the special forms."""
    mems = []
    for base in range(16):
        for disp in DISPS:
            mems.append(addr(base, disp=disp))
    bases = [0, 4, 5, 12, 13, 15, 3]
    scales = [1, 2, 4, 8]
    disps = [0, 1, 128, -129]
    k = 0
    for index in range(16):
        if index == 4:
            continue
        for _ in range(2):
            mems.append(addr(bases[k % len(bases)], index, scales[k % 4], disps[k % 4]))
            k += 1
    for index in [1, 9, 13]:
        mems.append(addr(None, index, 4, 16))
    mems.append(addr(None, 7, 8, -128))
    mems.append(addr(None, 12, 2, 0x12345678))
    mems.append(addr(disp=4096))
    mems.append(addr(disp=0x7FFFFFFF))
    for disp in [0, 16, -16, 0x7FFFFFFF, -0x80000000]:
        mems.append(addr(rip=True, disp=disp))
    return mems


def compact_mems():
    """The ModRM/SIB special cases with one representative each."""
    return [
        addr(0), addr(4), addr(5), addr(12), addr(13), addr(15),
        addr(3, disp=127), addr(4, disp=-128), addr(13, disp=128), addr(9, disp=-0x80000000),
        addr(5, 12, 8, 0), addr(13, 13, 4, -8), addr(4, 1, 2, 0x1000), addr(12, 15, 1, 64),
        addr(None, 6, 8, 24), addr(disp=4096), addr(rip=True, disp=0x40),
        addr(rip=True, disp=-0x80000000),
    ]


FULL = full_mems()
COMPACT = compact_mems()


def mem(size, text):
    return "%s ptr %s" % (size, text)


def groups():
    g = {}

    out = []
    for regs, size in WIDTHS:
        for i in range(16):
            out.append("mov %s, %s" % (regs[i], regs[(i * 5 + 3) % 16]))
            out.append("mov %s, %s" % (regs[(i * 7 + 1) % 16], regs[i]))
        for m in FULL:
            out.append("mov %s, %s" % (regs[2], mem(size, m)))
        for m in COMPACT:
            for r in [0, 4, 8, 15]:
                out.append("mov %s, %s" % (regs[r], mem(size, m)))
                out.append("mov %s, %s" % (mem(size, m), regs[r]))
        for m in COMPACT:
            for imm in [0, -1, 127, 0x12345678, -0x80000000]:
                out.append("mov %s, %d" % (mem(size, m), imm))
    for i in range(16):
        for imm in [0, 1, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF]:
            out.append("mov %s, %d" % (R32[i], imm))
        for imm in [0, -1, 0x7FFFFFFF, -0x80000000]:
            out.append("mov %s, %d" % (R64[i], imm))
        for imm in [0x100000000, 0xFFFFFFFFFFFFFFFF, 0x123456789ABCDEF0, 0x8000000000000000]:
            out.append("movabs %s, %d" % (R64[i], imm))
    for m in COMPACT:
        for r in range(16):
            out.append("mov %s, %s" % (mem("byte", m), R8[r]))
        for r in [0, 7, 8, 15]:
            out.append("mov %s, %s" % (mem("word", m), R16[r]))
        out.append("mov %s, 255" % mem("byte", m))
        out.append("mov %s, 65535" % mem("word", m))
        out.append("mov %s, 4660" % mem("word", m))
    g["mov"] = out

    out = []
    for regs, size in WIDTHS:
        for m in FULL:
            out.append("lea %s, %s" % (regs[13], mem(size, m).split(" ptr ")[1]))
        for r in range(16):
            out.append("lea %s, %s" % (regs[r], addr(r, 5 if r == 3 else (r + 1) % 16, 8, 16)))
    g["lea"] = out

    out = []
    for regs, size in WIDTHS:
        dst = "rax" if size == "qword" else "eax"
        for src_regs, src_size in [(R8, "byte"), (R16, "word")]:
            for r in range(16):
                out.append("movzx %s, %s" % (regs[r], src_regs[(r + 5) % 16]))
                out.append("movsx %s, %s" % (regs[(r + 3) % 16], src_regs[r]))
            for m in COMPACT:
                out.append("movzx %s, %s" % (regs[9], mem(src_size, m)))
                out.append("movsx %s, %s" % (dst, mem(src_size, m)))
    for r in range(16):
        out.append("movsxd %s, %s" % (R64[r], R32[(r + 9) % 16]))
    for m in COMPACT:
        out.append("movsxd r14, %s" % mem("dword", m))
    g["extend"] = out

    out = []
    for op in ALU:
        for regs, size in WIDTHS:
            for i in range(16):
                out.append("%s %s, %s" % (op, regs[i], regs[(i + 11) % 16]))
                out.append("%s %s, %s" % (op, regs[(i * 3 + 2) % 16], regs[i]))
            for m in COMPACT:
                out.append("%s %s, %s" % (op, regs[(len(m) + 3) % 16], mem(size, m)))
                out.append("%s %s, %s" % (op, mem(size, m), regs[len(m) % 16]))
            for r in [0, 1, 4, 8, 12, 15]:
                for imm in IMM32:
                    out.append("%s %s, %d" % (op, regs[r], imm))
            for m in COMPACT[::3]:
                for imm in [0, -1, 127, 128, -129, 0x7FFFFFFF]:
                    out.append("%s %s, %d" % (op, mem(size, m), imm))
        for m in COMPACT[::2]:
            for imm in [0, 127, 128, 255]:
                out.append("%s %s, %d" % (op, mem("byte", m), imm))
    g["alu"] = out

    out = []
    for regs, size in WIDTHS:
        for i in range(16):
            out.append("test %s, %s" % (regs[i], regs[(i + 6) % 16]))
            out.append("test %s, %s" % (regs[(i + 1) % 16], regs[i]))
        for m in COMPACT:
            out.append("test %s, %s" % (mem(size, m), regs[len(m) % 16]))
        for r in [0, 1, 4, 5, 8, 15]:
            for imm in [0, 1, 127, 128, -1, 0x7FFFFFFF, -0x80000000]:
                out.append("test %s, %d" % (regs[r], imm))
        for m in COMPACT[::2]:
            for imm in [1, -1, 0x10000]:
                out.append("test %s, %d" % (mem(size, m), imm))
    for m in COMPACT:
        out.append("test %s, 128" % mem("byte", m))
    g["test"] = out

    out = []
    for regs, size in WIDTHS:
        for op in ["not", "neg", "mul", "div", "idiv"]:
            for r in range(16):
                out.append("%s %s" % (op, regs[r]))
        for i in range(16):
            out.append("imul %s, %s" % (regs[i], regs[(i + 13) % 16]))
            out.append("imul %s, %s" % (regs[(i + 2) % 16], regs[i]))
        for m in COMPACT:
            out.append("imul %s, %s" % (regs[len(m) % 16], mem(size, m)))
        for r in REGS_SAMPLE:
            for imm in [0, 1, 127, 128, -128, -129, 0x7FFFFFFF]:
                out.append("imul %s, %s, %d" % (regs[r], regs[(r + 7) % 16], imm))
        for m in COMPACT[::2]:
            for imm in [3, -1000]:
                out.append("imul %s, %s, %d" % (regs[11], mem(size, m), imm))
    out.append("cqo")
    out.append("cdq")
    g["muldiv"] = out

    out = []
    for regs, size in WIDTHS:
        top = 63 if size == "qword" else 31
        for op in SHIFTS:
            for r in range(16):
                out.append("%s %s, cl" % (op, regs[r]))
            for r in REGS_SAMPLE:
                for count in [0, 1, 2, 17, top]:
                    out.append("%s %s, %d" % (op, regs[r], count))
        for r in range(16):
            out.append("bt %s, %d" % (regs[r], (r * 3) % (top + 1)))
            out.append("bt %s, %s" % (regs[r], regs[(r + 4) % 16]))
            out.append("bsf %s, %s" % (regs[r], regs[(r + 9) % 16]))
            out.append("bsr %s, %s" % (regs[(r + 2) % 16], regs[r]))
    g["bits"] = out

    out = []
    for cc in CONDS:
        for r in range(16):
            out.append("set%s %s" % (cc, R8[r]))
        for regs, size in WIDTHS:
            for r in REGS_SAMPLE:
                out.append("cmov%s %s, %s" % (cc, regs[r], regs[(r + 5) % 16]))
            for m in COMPACT[::4]:
                out.append("cmov%s %s, %s" % (cc, regs[13], mem(size, m)))
    g["cond"] = out

    out = []
    for regs, _ in WIDTHS:
        for a, b in [(1, 2), (2, 1), (0, 9), (9, 0), (1, 0), (0, 15), (8, 15), (4, 5), (12, 13),
                     (3, 7)]:
            out.append("xchg %s, %s" % (regs[a], regs[b]))
    out.append("xchg rax, rax")
    out.append("xchg eax, eax")
    for r in range(16):
        out.append("push %s" % R64[r])
        out.append("pop %s" % R64[r])
    for imm in [0, 1, 127, -128, 128, -129, 0x7FFFFFFF, -0x80000000]:
        out.append("push %d" % imm)
    g["stack"] = out

    out = []
    for disp in [0, 1, 127, 128, 1000, 0x12345, -2, -128, -132, -1000]:
        out.append("jmp end%+d" % disp)
    for disp in [0, 127, -128, 0x12345, -5, -1000]:
        out.append("jmp32 end%+d" % disp)
        out.append("call end%+d" % disp)
    for cc in CONDS:
        for disp in [0, 127, 128, -128, -200]:
            out.append("j%s end%+d" % (cc, disp))
        for disp in [0, -6, 0x12345, -1000]:
            out.append("j%s32 end%+d" % (cc, disp))
    for r in range(16):
        out.append("jmp %s" % R64[r])
        out.append("call %s" % R64[r])
    for m in COMPACT:
        out.append("jmp %s" % mem("qword", m))
        out.append("call %s" % mem("qword", m))
    out += ["ret", "int3", "ud2"]
    for n in range(1, 24):
        out.append("nops %d" % n)
    g["control"] = out

    out = []
    for i in range(16):
        j = (i * 5 + 3) % 16
        out.append("movsd %s, %s" % (XMM[i], XMM[j]))
        out.append("movaps %s, %s" % (XMM[j], XMM[i]))
        out.append("movq %s, %s" % (XMM[i], R64[(i + 1) % 16]))
        out.append("movq %s, %s" % (R64[i], XMM[(i + 2) % 16]))
        out.append("movd %s, %s" % (XMM[i], R32[(i + 3) % 16]))
        out.append("movd %s, %s" % (R32[i], XMM[(i + 4) % 16]))
        out.append("xorps %s, %s" % (XMM[i], XMM[i]))
    for m in FULL[::3]:
        out.append("movsd xmm9, %s" % mem("qword", m))
        out.append("movsd %s, xmm2" % mem("qword", m))
    for op in ["sqrtsd", "addsd", "mulsd", "subsd", "minsd", "divsd", "maxsd"]:
        for i in range(16):
            out.append("%s %s, %s" % (op, XMM[i], XMM[(i + 9) % 16]))
        for m in COMPACT:
            out.append("%s %s, %s" % (op, XMM[len(m) % 16], mem("qword", m)))
    for op in ["andpd", "andnpd", "orpd", "xorpd"]:
        for i in range(16):
            out.append("%s %s, %s" % (op, XMM[i], XMM[(i + 3) % 16]))
        for m in COMPACT[::2]:
            out.append("%s %s, %s" % (op, XMM[len(m) % 16], mem("xmmword", m)))
    for op in ["unpcklpd", "unpckhpd", "sqrtpd", "divpd"]:
        for i in range(16):
            for j in [0, 5, 11]:
                out.append("%s %s, %s" % (op, XMM[i], XMM[(i + j) % 16]))
    for dst, src, lanes in [(0, 0, 0), (3, 12, 238), (12, 3, 27), (15, 15, 255)]:
        out.append("pshufd %s, %s, %d" % (XMM[dst], XMM[src], lanes))
    for op in ["ucomisd", "comisd"]:
        for i in range(16):
            out.append("%s %s, %s" % (op, XMM[i], XMM[(i + 7) % 16]))
        for m in COMPACT:
            out.append("%s %s, %s" % (op, XMM[(len(m) + 1) % 16], mem("qword", m)))
    for regs, size in WIDTHS:
        for i in range(16):
            out.append("cvtsi2sd %s, %s" % (XMM[i], regs[(i + 5) % 16]))
            out.append("cvttsd2si %s, %s" % (regs[i], XMM[(i + 6) % 16]))
            out.append("cvtsd2si %s, %s" % (regs[(i + 1) % 16], XMM[i]))
        for m in COMPACT:
            out.append("cvtsi2sd %s, %s" % (XMM[len(m) % 16], mem(size, m)))
            out.append("cvttsd2si %s, %s" % (regs[len(m) % 16], mem("qword", m)))
            out.append("cvtsd2si %s, %s" % (regs[(len(m) + 2) % 16], mem("qword", m)))
    for i in range(16):
        for imm in [8, 9, 10, 11]:
            out.append("roundsd %s, %s, %d" % (XMM[i], XMM[(i + imm) % 16], imm))
    for m in COMPACT:
        out.append("roundsd %s, %s, 9" % (XMM[len(m) % 16], mem("qword", m)))
    for i in range(16):
        for j in [0, 3, 8, 15]:
            out.append("vfmsub231sd %s, %s, %s"
                       % (XMM[i], XMM[(i + j) % 16], XMM[(i * 5 + j + 1) % 16]))
    g["sse"] = out

    out = []
    for regs, _ in WIDTHS:
        for dst, src in [(0, 1), (8, 5), (7, 14), (11, 11)]:
            out.append("blsr %s, %s" % (regs[dst], regs[src]))
        for op in ["shlx", "shrx", "sarx"]:
            for dst, src, count in [(0, 1, 2), (9, 1, 2), (0, 12, 3), (5, 2, 15),
                                    (8, 15, 14), (11, 11, 11)]:
                out.append("%s %s, %s, %s" % (op, regs[dst], regs[src], regs[count]))
    g["bmi"] = out
    return g


def source_for(index, text):
    """Assembler source for one case; returns (prefix, body, suffix)."""
    mnemonic, _, rest = text.partition(" ")
    if mnemonic == "nops":
        return "", ".nops %s" % rest, ""
    if rest.startswith("end"):
        disp = int(rest[3:])
        forced = mnemonic.endswith("32")
        name = mnemonic[:-2] if forced else mnemonic
        if name == "call" or forced:
            length = 5 if name in ("jmp", "call") else 6
        else:
            length = 2 if -128 <= disp <= 127 else (5 if name == "jmp" else 6)
        body = "%s%s Lt%d" % ("{disp32} " if forced else "", name, index)
        if disp >= 0:
            return "", body, ".fill %d, 1, 0x90\nLt%d:" % (disp, index)
        before = -disp - length
        assert before >= 0, text
        return "Lt%d:\n.fill %d, 1, 0x90" % (index, before), body, ""
    return "", text, ""


def macho_sections(path):
    """The contents of the `__text` and `__data` sections of a Mach-O object."""
    data = open(path, "rb").read()
    magic, _, _, _, ncmds, _, _, _ = struct.unpack_from("<IiiIIIII", data, 0)
    assert magic == 0xFEEDFACF
    offset = 32
    sections = {}
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, offset)
        if cmd == 0x19:  # LC_SEGMENT_64
            nsects = struct.unpack_from("<I", data, offset + 64)[0]
            sect = offset + 72
            for _ in range(nsects):
                sectname = data[sect:sect + 16].rstrip(b"\0").decode()
                _, size_, off = struct.unpack_from("<QQI", data, sect + 32)
                sections[sectname] = data[off:off + size_]
                sect += 80
        offset += size
    return sections


def assemble(cases):
    """Assembles `cases` and returns `(case, bytes)` pairs.

    Case boundaries are assembler-local labels (`Lc`/`Le`); real symbols would split the
    section into Mach-O atoms and turn branches into relocations. A data section records
    each case's offset and length as label differences, resolved by the assembler.
    """
    lines = [".intel_syntax noprefix", ".text", "Lbase:"]
    table = [".data"]
    for index, text in enumerate(cases):
        prefix, body, suffix = source_for(index, text)
        if prefix:
            lines.append(prefix)
        lines.append("Lc%d:" % index)
        lines.append(body)
        lines.append("Le%d:" % index)
        if suffix:
            lines.append(suffix)
        table.append(".long Lc%d - Lbase" % index)
        table.append(".long Le%d - Lc%d" % (index, index))
    lines += table
    with tempfile.TemporaryDirectory() as tmp:
        source = os.path.join(tmp, "golden.s")
        obj = os.path.join(tmp, "golden.o")
        with open(source, "w") as handle:
            handle.write("\n".join(lines) + "\n")
        subprocess.run(["clang", "-c", "-target", "x86_64-apple-macos", "-masm=intel",
                        source, "-o", obj], check=True)
        sections = macho_sections(obj)
    text = sections["__text"]
    offsets = sections["__data"]
    result = []
    for index, case in enumerate(cases):
        start, length = struct.unpack_from("<II", offsets, 8 * index)
        result.append((case, text[start:start + length]))
    return result


def main():
    os.makedirs(OUT, exist_ok=True)
    total = 0
    for name, cases in sorted(groups().items()):
        assembled = assemble(cases)
        with open(os.path.join(OUT, name + ".txt"), "w") as handle:
            for case, code in assembled:
                assert code, case
                handle.write("%s => %s\n" % (case, code.hex(" ")))
        total += len(assembled)
        print("%-8s %5d" % (name, len(assembled)))
    print("total    %5d" % total)


if __name__ == "__main__":
    sys.exit(main())
