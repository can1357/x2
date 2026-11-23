# tier: 6
# features: code
# expect: stdout

import sys
from types import CodeType, FunctionType

from _wire import code_fields


def square(n):
    return n * n


fields = list(code_fields(square.__code__))
assert FunctionType(CodeType(*fields), {})(4) == 16
original = fields[6]
changed = bytearray(original)
# Flip the first payload byte after the x2 tag, preserving its NOP encoding.
changed[9] ^= 1
for label, damaged in (('changed', bytes(changed)), ('truncated', original[:-2])):
    fields[6] = damaged
    try:
        result = CodeType(*fields)
    except Exception as exc:
        result = exc
    if sys.implementation.name == 'x2':
        assert isinstance(result, Exception), f'{label} opaque bytecode was accepted'
    # CPython's constructor may accept corrupted bytes; never execute them.
    print(label, isinstance(result, (CodeType, Exception)))
