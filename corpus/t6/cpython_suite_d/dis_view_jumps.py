# tier: 6
# features: dis, cpython_suite
# expect: stdout
# Instruction streams of any implementation's code objects: opcodes agree with dis.opmap,
# jumps go to labelled instructions and carry positions, line starts agree with co_lines,
# and Bytecode.dis matches dis.dis (test_patma's jump threading, test_dis's invariants).
import dis
import io


def branchy(v):
    x = 0
    match v:
        case 1:
            if x < 0:
                x = 1
        case 2:
            while x < 3:
                x += 1
    for i in range(3):
        if i is None or i in (1, 2):
            continue
        x -= i
    return x


def handlers(x):
    try:
        with x:
            return 1
    except (KeyError, ValueError) as e:
        return e


def check(function):
    instructions = list(dis.get_instructions(function))
    offsets = [i.offset for i in instructions]
    jumps = [i for i in instructions if i.opcode in dis.hasjump]
    labels = {i.offset: i.label for i in instructions if i.is_jump_target}
    code = function.__code__
    starts = dict(dis.findlinestarts(code))
    lines = {line for _, _, line in code.co_lines()}
    print(
        function.__name__,
        all(i.opcode == dis.opmap[i.opname] for i in instructions),
        offsets == sorted(set(offsets)),
        {j.argval for j in jumps} == set(labels),
        all(j.jump_target == j.argval and j.positions.lineno is not None for j in jumps),
        all(j.argrepr == f"to L{labels.get(j.argval)}" for j in jumps),
        set(starts.values()) == lines,
        all(i.starts_line == (i.offset in starts) for i in instructions),
    )
    return sorted(line - code.co_firstlineno for line in lines if line is not None)


print(check(branchy))
check(handlers)
text = io.StringIO()
dis.dis(branchy, file=text)
print(text.getvalue() == dis.Bytecode(branchy).dis())
