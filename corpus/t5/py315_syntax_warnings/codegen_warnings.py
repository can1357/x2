# tier: 5
# features: syntaxwarning, compile, warnings
# expect: stdout
# Code generation SyntaxWarnings: 'is' with literals, calling or indexing literals, finally.
import warnings

def warned(src, filename="<case>"):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        compile(src, filename, "exec")
    return [(w.category.__name__, w.lineno, str(w.message), w.filename) for w in caught]

cases = [
    "x = 1 is 1",
    "x = y is not 'a'",
    "x = y is (1, 2)",
    "x = y is ()",
    "x = y is (1, z)",
    "x = y is -1",
    "x = y is None or y is ... or y is True",
    "x = 1 is y is 2",
    "x = y is b'' or y is 1.5 or y is 2j",
    "x = y is f'a'",
    "x = y is __debug__",
    "assert (1, 2)",
    "assert ()",
    "assert (x, 'message')",
    "f = (1, 2)(3)",
    "f = 'a'(3)",
    "f = [1](2) + [i for i in y]()",
    "f = {1}() + {}() + {k: 1 for k in y}()",
    "f = (x for x in y)()",
    "f = f'a'() + t'b'()",
    "f = None() + 1() + __debug__()",
    "f = (lambda: 0)() + (x)()",
    "s = 1[0] + None[0] + ...[0] + 1.5[x] + 1j[0]",
    "s = {1}[0] + {i for i in y}[0] + (lambda: 0)[0] + t'x'[0]",
    "s = 'a'[0] + b'a'[0] + (1, 2)[0] + [1][0] + {1: 2}[0]",
    "i = 'abc'['a']",
    "i = (1, 2)[1.5] + [1][()] + [i for i in y][None]",
    "i = f'x'['a'] + b'a'[None] + 'a'[1j]",
    "i = 'a'[x] + [1][1:2] + 'ab'[1:'a'] + 'a'[True]",
]
for src in cases:
    try:
        result = warned(src)
    except SyntaxError as err:
        print(repr(src), "SyntaxError", err.msg, err.lineno)
        continue
    print(repr(src))
    for category, line, message, filename in result:
        print("   ", category, line, filename, message)
print(warned("x = 1 is 1", "named.py"))
