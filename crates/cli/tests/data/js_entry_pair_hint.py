import io
import marshal
import struct
import sys
import tracemalloc
import types
import _x2
from js_entry_pair_subject import entries, walk


def exercise(fn):
    visits = []
    rows = entries()
    for _ in range(8):
        assert fn(rows, visits.append) == 1050
    assert visits == [1, 2, 3, 4] * 8


if sys.argv[1] == 'observe':
    tracemalloc.start()
    try:
        exercise(walk)
    finally:
        tracemalloc.stop()
else:
    code = walk.__code__
    consts = code.co_consts
    length, source, hint = consts[-1]
    assert consts[-2] is hint
    site, a, b, body = struct.unpack('<4I', hint)
    listing = io.StringIO()
    _x2.dis(walk, file=listing)
    step = next(int(line.split()[0]) for line in listing.getvalue().splitlines() if ' ITER_NEXT ' in line)
    assert step > body
    # Both records have valid slots, boundaries and liveness: only the canonical
    # operation proof rejects swapped stores and a jump over the visit() body.
    for fields in [(site, b, a, body), (site, a, b, step)]:
        wrong = struct.pack('<4I', *fields)
        replaced = code.replace(co_consts=consts[:-2] + (wrong, (length, source, wrong)))
        for candidate in (replaced, marshal.loads(marshal.dumps(replaced))):
            exercise(types.FunctionType(candidate, walk.__globals__))
print('guarded entry pairs ok')
