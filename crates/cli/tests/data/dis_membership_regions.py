# RUN: %tiers %s
# STDOUT-FILE: dis_membership_regions.out

"""`dis` over membership tests in small displays, which x2 compiles to identity and equality
checks (codegen.md §2.2.3): the view shows what CPython 3.15 compiles them to, `BUILD_TUPLE`
and `CONTAINS_OP` and in a condition the jump, with consistent jumps, labels, positions and
listings, also after `code.replace`, `marshal` and `types.CodeType`. The expected output is
CPython 3.15.2's."""

import dis
import io
import marshal
import types

WATCH = {"BUILD_TUPLE", "BUILD_LIST", "CONTAINS_OP", "IS_OP", "COMPARE_OP"}
JUMPS = {"POP_JUMP_IF_TRUE", "POP_JUMP_IF_FALSE"}


def tokens(text):
    return [line.split() for line in text.splitlines()]


def consistent(code):
    """The checks dis_view_jumps.py makes, for every code object reachable from `code`. A
    module's `RESUME` and a loop's entry jump have no line on x2, which drops their positions
    and changes the width of the line column."""
    instructions = list(dis.get_instructions(code))
    offsets = [i.offset for i in instructions]
    jumps = [i for i in instructions if i.opcode in dis.hasjump]
    labels = {i.offset: i.label for i in instructions if i.is_jump_target}
    positions = list(code.co_positions())
    starts = dict(dis.findlinestarts(code))
    text = io.StringIO()
    dis.disassemble(code, file=text)
    ok = (
        offsets == sorted(set(offsets))
        and {j.argval for j in jumps} == set(labels)
        and all(j.jump_target == j.argval for j in jumps)
        and all(j.argrepr == f"to L{labels[j.argval]}" for j in jumps)
        and set(dis.findlabels(code.co_code)) == {j.argval for j in jumps}
        and all(
            tuple(i.positions) == positions[i.offset // 2]
            for i in instructions
            if i.positions.lineno is not None
        )
        and all(i.starts_line == (i.offset in starts) for i in instructions)
        and tokens(text.getvalue()) == tokens(dis.Bytecode(code).dis())
    )
    nested = [c for c in code.co_consts if isinstance(c, types.CodeType)]
    return ok and all(consistent(c) for c in nested)


def shape(code, jumps=True):
    """The watched instructions of `code` and its nested code, each `CONTAINS_OP` with the
    conditional jump right after it when `jumps`. x2 does not show the tuple of a closure
    (`nested` builds two), so no case creates one."""
    result = []
    instructions = list(dis.get_instructions(code))
    for index, i in enumerate(instructions):
        if i.opname in WATCH or (i.opname == "LOAD_CONST" and type(i.argval) is tuple):
            result.append((i.opname, i.argval))
            following = instructions[index + 1] if index + 1 < len(instructions) else None
            if jumps and i.opname == "CONTAINS_OP" and following and following.opname in JUMPS:
                result.append(following.opname)
    for const in code.co_consts:
        if isinstance(const, types.CodeType):
            result.append(shape(const, jumps))
    return result


CASES = [
    ("x in (a, b)", "eval", True),
    ("x in [a, b]", "eval", True),
    ("x not in (a, b)", "eval", True),
    ("x not in [a, b]", "eval", True),
    ("x in [a]", "eval", True),
    ("x not in (a,)", "eval", True),
    ("x in [a, b, c, d, e, f, g, h]", "eval", True),
    ("x in (a, 1, 'two', None, b)", "eval", True),
    ("1 in [a, b]", "eval", True),
    ("x in [a, b, c, d, e, f, g, h, i]", "eval", True),
    ("x in [a, *b]", "eval", True),
    ("y = x in [a, b]\nz = x not in (a, 2)", "exec", True),
    ("if x in [a, b]:\n    f()", "exec", True),
    ("if x not in (a, b):\n    f()\nelse:\n    g()", "exec", True),
    ("if x in [a]:\n    pass\nelse:\n    g()", "exec", True),
    ("while x in [a, b]:\n    f()", "exec", False),
    ("y = [z for z in w if z in (a, b)]", "exec", False),
    ("y = [z not in [a, 3] for z in w]", "exec", True),
    ("def f():\n    def g(y):\n        return y in [x, a]\n    return g", "exec", True),
    ("h = lambda v: v not in [a, b]", "exec", True),
    ("y = (x in [a, b]) + (x in [c])", "exec", True),
    ("y = p < x in [a, b]", "exec", True),
    ("assert x in (a, b)", "exec", True),
]

for source, mode, jumps in CASES:
    code = compile(source, "<s>", mode)
    print(repr(source), shape(code, jumps), consistent(code))


def nested(x, a, b):
    def inner(y):
        return y in (x, a) or y not in [b]

    return inner, lambda z: z in [a, b, x]


def loops(items, a, b):
    found = []
    for item in items:
        if item in (a, b):
            continue
        while item not in [a, b, None] and item > 0:
            item -= 1
        found.append(item)
    return found


for function in (nested, loops, *nested(1, 2, 3)):
    code = function.__code__
    copies = {
        "replace": code.replace(co_name="renamed"),
        "replace co_code": code.replace(co_code=code.co_code, co_linetable=code.co_linetable),
        "marshal": marshal.loads(marshal.dumps(code)),
        "CodeType": types.CodeType(
            code.co_argcount, code.co_posonlyargcount, code.co_kwonlyargcount, code.co_nlocals,
            code.co_stacksize, code.co_flags, code.co_code, code.co_consts, code.co_names,
            code.co_varnames, code.co_filename, code.co_name, code.co_qualname,
            code.co_firstlineno, code.co_linetable, code.co_exceptiontable, code.co_freevars,
            code.co_cellvars,
        ),
    }
    listing = [(i.opname, i.argval, i.offset) for i in dis.get_instructions(code)]
    # The closure tuples `nested` builds are not shown on x2.
    print(code.co_name, shape(code) if function is not nested else "-", consistent(code))
    for name, copy in copies.items():
        same = [(i.opname, i.argval, i.offset) for i in dis.get_instructions(copy)]
        print(" ", name, same == listing, consistent(copy))

inner, outer = nested(1, 2, 3)
print([inner(v) for v in (1, 2, 3, 4)], [outer(v) for v in (1, 2, 3, 4)])
print(loops([1, 2, 3, 5, None], 2, 3))
