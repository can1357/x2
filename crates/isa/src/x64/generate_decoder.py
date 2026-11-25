"""Compile the selected iced profile into read-only Rust data (never a build step).

OpCodeInfo describes how to *encode* a form, not which overlapping form Intel
will *decode*. For example, 0F 1E /r can be a reserved NOP or ENDBR64. Ask the
public 64-bit Decoder for the winning code before filtering it; don't reconstruct
precedence from the order of iced enums or treat an omitted form as a fallback.
No assembler, formatter, code execution, or decoder library is used by Rust.
"""
from collections import defaultdict
from itertools import groupby, product

from iced_x86 import Code, Decoder, DecoderOptions, EncodingKind, MemorySizeExt


FLAG_NAMES = ('lock', 'rep', 'repne', 'xacquire', 'xrelease', 'bnd', 'notrack')
STRING_MEMORY = {'SEG_RSI', 'ES_RDI', 'SEG_RDI'}
ESCAPES = (b'', b'\x0f', b'\x0f\x38', b'\x0f\x3a')


def listing_form(o, kinds):
    """Visible operands in the LLVM Intel listing, independent of encoder arguments."""
    mnemonic = o.instruction_string.split()[0].lower()
    mnemonic = {'reservednop': 'nop', 'sal': 'shl', 'vpcmpestrm64': 'vpcmpestrm',
                'vpcmpestri64': 'vpcmpestri'}.get(mnemonic, mnemonic)
    args = list(kinds)
    string = bool(STRING_MEMORY.intersection(kinds))
    if string or 'SEG_RBX_AL' in kinds:  # string instructions and XLAT have no visible operands
        args.clear()
    elif 'IMM8_CONST_1' in args:
        args.remove('IMM8_CONST_1')
    if mnemonic in ('lar', 'lsl'):
        args[1] = 'R16_OR_MEM'  # the selector, not the result width
    if mnemonic.removeprefix('v') in ('movmskps', 'movmskpd', 'pmovmskb',
                                      'pinsrw', 'pinsrb', 'pextrw', 'pextrb'):
        args = [{'R64_REG': 'R32_REG', 'R64_OR_MEM': 'R32_OR_MEM'}.get(k, k) for k in args]
    assert len(args) <= 4
    modrm = (o.op_code_len == 2 or o.is_group or 'MEM' in kinds or
             any(k.endswith(('_RM', '_OR_MEM', '_REG')) for k in kinds))
    bits = MemorySizeExt.size(o.memory_size) * 8
    flags = [f.upper() for f in FLAG_NAMES if getattr(o, 'can_use_' + f + '_prefix')]
    if string:
        flags.append('STRING')
    return mnemonic, tuple(args), bits, modrm, ' | '.join(flags) or '0'


class Decisions:
    """Intern identical subtrees. A uniform decision disappears entirely."""
    def __init__(self):
        self.nodes = {}

    def node(self, field, children):
        if children.count(children[0]) == len(children):
            return children[0]
        key = field, children
        if key not in self.nodes:
            self.nodes[key] = -1 - len(self.nodes)
        return self.nodes[key]

    def tree(self, fields, values):
        for field, width in reversed(fields):
            values = [self.node(field, tuple(values[i:i + width]))
                      for i in range(0, len(values), width)]
        (root,) = values
        return root


# PP 1 is the legacy 66 prefix, represented independently by Op16 because it
# can also accompany F2/F3. Both PP 0 and PP 1 therefore mean 'no REP' here.
def legacy_head(table, op, pp, op16, w, addr32, r, b):
    rex = (w << 3) | (r << 2) | b
    return ((b'\x67' if addr32 else b'') + (b'\x66' if op16 else b'') +
            (b'', b'', b'\xf3', b'\xf2')[pp] + (bytes([0x40 | rex]) if rex else b'') +
            ESCAPES[table] + bytes([op]))


def vex_head(table, op, pp, l, w, vused, addr32, r, b):
    return ((b'\x67' if addr32 else b'') +
            bytes([0xc4, (((r << 2 | b) ^ 7) << 5) | table,
                   (w << 7) | ((vused ^ 15) << 3) | (l << 2) | pp, op]))


LEGACY_FIELDS = [('Pp', 4), ('Op16', 2), ('W', 2), ('Addr32', 2), ('R', 2), ('B', 2)]
VEX_FIELDS = [('Pp', 4), ('L', 2), ('W', 2), ('Vused', 2), ('Addr32', 2), ('R', 2), ('B', 2)]
MODRM_FIELDS = [('Mod', 4), ('Reg', 8), ('Rm', 8)]


def selector(page, op, modrm, reserved_nop, codes, decisions):
    """Enumerate form selectors, NOT instruction bytes or operand values.

    ModRM exhausts all 256 values (including fixed secondary opcodes). We keep
    R/B because CR8 and NOP/XCHG are not ordinary register-number extensions.
    X extends a SIB index only: there are no VSIB forms in this profile. SIB,
    displacement and immediate values do not select forms in these opcode maps.
    VEX.vvvv is a four-bit register operand or it must encode all ones; the
    profile has no register-alias constraints (asserted below). Thus v=0,1
    represents *decoded* zero/nonzero, not two preferred register numbers.
    LOCK is checked against the selected form and ModRM by the caller.
    """
    vex = page >= 4
    table = page - 3 if vex else page
    fields = VEX_FIELDS if vex else LEGACY_FIELDS
    head = vex_head if vex else legacy_head
    # The padding satisfies any SIB/disp/imm read; the actual input remains
    # bounded by the 15-byte cursor when decoded by Rust. No program is run.
    tails = [bytes([i]) + bytes(14) for i in range(256 if modrm else 1)]
    prefix_values = []
    by_head = {}  # PP0/1 share their legacy probe bytes
    by_modrm = {}  # most prefix variants share the same ModRM decision tree
    for state in product(*(range(width) for _, width in fields)):
        prefix = head(table, op, *state)
        if prefix not in by_head:
            if reserved_nop and state[0] < 2:
                # The emitter can select any ModRM of an unqualified reserved NOP.
                # Some CPUs interpret these bytes as hints (PREFETCHW, CLDEMOTE).
                # Keep in-profile hints ahead of NOP, but never rescue a distinct
                # mandatory F2/F3 opcode such as ENDBR64.
                def leaf(data):
                    code = Decoder(64, data).decode().code
                    return codes[code] or codes[Decoder(
                        64, data, options=DecoderOptions.FORCE_RESERVED_NOP).decode().code]
                leaves = tuple(leaf(prefix + tail) for tail in tails)
            else:
                leaves = tuple(codes[Decoder(64, prefix + tail).decode().code] for tail in tails)
            if leaves not in by_modrm:
                by_modrm[leaves] = decisions.tree(MODRM_FIELDS, leaves) if modrm else leaves[0]
            by_head[prefix] = by_modrm[leaves]
        prefix_values.append(by_head[prefix])
    return decisions.tree(fields, prefix_values)


def chunks(items, n, indent='    '):
    return [indent + ', '.join(map(str, items[i:i + n])) + ',' for i in range(0, len(items), n)]


def generate_decoder(path, profile, kind_names):
    forms_by_code = {}
    buckets = defaultdict(bool)
    reserved_nops = set()
    for name, o, _ in profile:
        kinds = [kind_names[k] for k in o.op_kinds()]
        assert not (o.requires_unique_reg_nums or o.requires_unique_dest_reg_num or o.fwait), name
        assert all('VSIB' not in k and (not k.endswith('_VVVV') or
                   k in ('R32_VVVV', 'R64_VVVV', 'XMM_VVVV', 'YMM_VVVV')) for k in kinds), name
        form = listing_form(o, kinds)
        forms_by_code[o.code] = form
        assert o.op_code_len in (1, 2) and 0 <= o.table <= 3, name
        page = o.table + (3 if o.encoding == EncodingKind.VEX else 0)
        primary = o.op_code >> (8 * (o.op_code_len - 1))
        opcode_register = any(k.endswith('_OPCODE') for k in kinds)
        assert not opcode_register or primary % 8 == 0, name
        for op in range(primary, primary + (8 if opcode_register else 1)):
            buckets[page, op] |= form[3]
            if name.startswith('RESERVEDNOP_'):
                reserved_nops.add((page, op))

    # Code IDs not in the selected profile map straight to the invalid leaf 0.
    forms = sorted(set(forms_by_code.values()))
    form_ids = {f: i + 1 for i, f in enumerate(forms)}
    codes = [0] * (max(v for k, v in vars(Code).items() if k.isupper() and isinstance(v, int)) + 1)
    for code, form in forms_by_code.items():
        codes[code] = form_ids[form]
    decisions = Decisions()
    pages = [[0] * 256 for _ in range(7)]
    for (page, op), modrm in sorted(buckets.items()):
        pages[page][op] = selector(page, op, modrm, (page, op) in reserved_nops, codes, decisions)

    out = ['// Generated by generate.py from iced-x86 1.21.0. See ../ICED-LICENSE.',
           '// Do not edit. Form IDs are one-based; negative IDs refer to decision nodes.', '',
           '#[derive(Copy, Clone)]', '#[allow(non_camel_case_types, clippy::upper_case_acronyms, reason = "the operand kinds keep iced-x86\'s names")]',
           'pub(super) enum Kind {']
    signatures = sorted({f[1] for f in forms})
    kinds = sorted({k for args in signatures for k in args})
    out += chunks(kinds, 6) + ['}', '', 'use Kind::*;', 'static ARGS: &[&[Kind]] = &[']
    out += [f'    &[{", ".join(args)}],' for args in signatures]
    out += ['];', '', '// (operand signature, memory bits, consumes ModRM/fixed byte, prefix flags)',
            'static FORMS: &[Form] = forms![']
    for mnemonic, group in groupby(forms, key=lambda f: f[0]):
        rows = [f'({signatures.index(args)}, {bits}, {str(modrm).lower()}, {flags})'
                for _, args, bits, modrm, flags in group]
        out += [f'    "{mnemonic}" => ['] + chunks(rows, 2, '        ') + ['    ],']
    out += ['];', '', 'static OPCODES: [[i16; 256]; 7] = [']
    for label, page in zip(('legacy', '0F', '0F38', '0F3A', 'VEX.0F', 'VEX.0F38', 'VEX.0F3A'), pages):
        out += [f'    [ // {label}'] + chunks(page, 16, '        ') + ['    ],']
    out += ['];', '', 'use Field::*;', 'static NODES: &[(Field, u16)] = &[']
    nodes, edges = [], []
    for field, children in decisions.nodes:
        nodes.append(f'({field}, {len(edges)})')
        edges.extend(children)
    assert len(nodes) < 32768 and len(forms) < 32768 and len(edges) < 65536
    out += chunks(nodes, 6) + ['];', '', 'static EDGES: &[i16] = &['] + chunks(edges, 16) + ['];']
    path.write_text('\n'.join(out) + '\n')
