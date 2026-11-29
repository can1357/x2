# RUN: --jit=off --baseline=off %s
# RUN: --jit=off --baseline=always %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --jit-stress %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --gc-stress %s
# STDOUT: nan payloads ok

# Binary32 NaN patterns (signaling, payload-carrying, negative) read from array('f')
# flow through arithmetic, containers, calls, exits and side traces. Every float object
# they become is the canonical quiet NaN with its sign, as struct.pack shows, and a copy
# into another array('f') writes the binary32 of that boxed float.
import math
from array import array
from struct import pack, unpack

WORDS = [0x7fc00001, 0x7f800001, 0xff800005, 0xffc12345, 0xffffffff, 0x7fffffff,
         0xff800fff, 0x3fc00000]
NANS = 7
source = array('f')
source.frombytes(pack('<%dI' % len(WORDS), *WORDS))


def negative(k):
    return WORDS[k] >> 31 == 1


def canonical(v, neg):
    return type(v) is float and v != v and pack('<d', v) == pack('<Q', 0xfff8 << 48 if neg else 0x7ff8 << 48)


def expect(v, k, scale, label):
    if k < NANS:
        assert canonical(v, negative(k) != (scale < 0)), (label, k, v, pack('<d', v) if type(v) is float else v)
    else:
        assert v == 1.5 * scale, (label, k, v)


class Cell:
    def __init__(self):
        self.v = 0.0


def passed(x):
    return [x]


def spread(n):
    items, fields, table, literals, tuples, calls, closures = [], [], {}, [], [], [], []
    for i in range(n):
        k = i % len(WORDS)
        x = source[k]
        y = x * 2.0
        items.append(y)
        cell = Cell()
        cell.v = -x
        fields.append(cell)
        table[i] = x
        literals.append({'a': x, 'b': y})
        tuples.append((x, y))
        calls.append(passed(y))
        closures.append(lambda x=x: x)
    for i in range(n):
        k = i % len(WORDS)
        expect(items[i], k, 2, 'list')
        expect(fields[i].v, k, -1, 'attribute')
        expect(table[i], k, 1, 'dict')
        expect(literals[i]['a'], k, 1, 'literal')
        expect(literals[i]['b'], k, 2, 'literal product')
        expect(tuples[i][0], k, 1, 'tuple')
        expect(calls[i][0], k, 2, 'argument')
        expect(closures[i](), k, 1, 'closure')


def helpers(n):
    ok = 0
    for i in range(n):
        k = i % NANS
        x = source[k]
        if math.copysign(1.0, x) == (-1.0 if negative(k) else 1.0) and math.isnan(x) and not math.isfinite(x):
            ok += 1
        if str(x) == 'nan' and repr(-x) == 'nan' and x.hex() == 'nan' and float(x) != x:
            ok += 1
        if canonical(abs(x), False) and canonical(math.fabs(x), False) and canonical(max(x, x), negative(k)):
            ok += 1
    return ok


def exits(n):
    mixed = [i % NANS for i in range(n)] + ['stop']
    last = neg = 0.0
    k = 0
    for at in mixed:
        if type(at) is not int:
            break
        k = at
        last = source[k] + 1.0
        neg = -source[k]
    return last, neg, k


def sides(n):
    out = []
    carried = source[0]
    for i in range(n):
        k = i % NANS
        x = source[k] * 3.0
        if i >= n // 2:
            out.append(x)
            out.append(carried)
        carried = x
    return out


def produce(n):
    for i in range(n):
        yield source[i % NANS] / 2.0


def copies(n):
    into = array('f', [0.0] * len(WORDS))
    for i in range(n):
        k = i % len(WORDS)
        into[k] = source[k]
    for k in range(len(WORDS)):
        word = unpack('<I', into.tobytes()[4 * k:4 * k + 4])[0]
        if k < NANS:
            assert word == (0xffc00000 if negative(k) else 0x7fc00000), (k, hex(word))
        else:
            assert word == WORDS[k], (k, hex(word))


N = 96
spread(N)
assert helpers(N) == 3 * N
for extra in range(3):
    last, neg, k = exits(N + extra)
    assert canonical(last, negative(k)) and canonical(neg, not negative(k)), ('exit', k)
side = sides(N)
for j in range(0, len(side), 2):
    i = N // 2 + j // 2
    assert canonical(side[j], negative(i % NANS)), ('side trace', i)
    assert canonical(side[j + 1], negative((i - 1) % NANS)), ('carried', i)
for i, v in enumerate(produce(N)):
    assert canonical(v, negative(i % NANS)), ('generator', i)
copies(N)
assert source.tobytes() == pack('<%dI' % len(WORDS), *WORDS)
print('nan payloads ok')
