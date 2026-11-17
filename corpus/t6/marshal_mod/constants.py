# tier: 6
# features: marshal, code
# expect: stdout
import marshal
from _codecheck import roundtrip, run, same
SOURCE = '''
"""Module doc."""
INTS = (0, -1, 2**46 - 1, 2**46, -2**46, -2**46 - 1, 2**63, -(2**200), 7 ** 77)
FLOATS = (1.5, -0.0, float('inf'), 1e308, 5e-324, 2j, 1 - 3.5j, -0j)
TEXT = ('', 'ascii', 'é∂', '😀', '\\udc80x', 'a' * 300, 'é' * 300)
BLOBS = (b'', b'\\x00\\xff', b'x' * 300, None, ..., True, False)
NESTED = ((1, (2, ('three', (4.0,)))), frozenset({4, 5}), frozenset())
def folded(seq):
    return seq[1:3], seq[::2], seq[-1:None:-1], 'abc'[1:]
def kinds():
    return [type(c).__name__ for c in kinds.__code__.co_consts[1:]]
VALUES = (INTS, FLOATS, TEXT, BLOBS, NESTED, folded([1, 2, 3, 4]))
'''
original = compile(SOURCE, 'constants.py', 'exec')
for version in range(marshal.version + 1):
    try:
        loaded = roundtrip(original, version)
    except ValueError as error:
        print(version, 'ValueError', error)
        continue
    print(version, type(loaded).__name__, same(original, loaded))
first, second = run(original), run(roundtrip(original))
print(first['VALUES'] == second['VALUES'], second['__doc__'])
for group in second['VALUES']:
    print(repr(group)[:160])
print(sorted(second['NESTED'][1]), [type(v).__name__ for v in second['FLOATS']])
slice_free = compile('x = (1, 2)[0]\ny = -5', 's', 'exec')
print([sorted(run(roundtrip(slice_free, v)).items())[-2:] for v in range(5)])
