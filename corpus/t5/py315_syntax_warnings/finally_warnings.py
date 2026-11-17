# tier: 5
# features: syntaxwarning, compile, warnings
# expect: stdout
# PEP 765: 'return', 'break' and 'continue' directly in a 'finally' block warn.
import warnings

def warned(src, filename="<case>"):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        compile(src, filename, "exec")
    return [(w.category.__name__, w.lineno, str(w.message), w.filename) for w in caught]

cases = [
    "def f():\n    try:\n        pass\n    finally:\n        return 1",
    "for x in y:\n    try:\n        pass\n    finally:\n        break",
    "while y:\n    try:\n        pass\n    finally:\n        continue",
    "try:\n    pass\nfinally:\n    for x in y:\n        break",
    "try:\n    pass\nfinally:\n    def g():\n        return 1",
    "def f():\n    try:\n        pass\n    finally:\n        try:\n            pass\n        finally:\n            return 2",
    "def f():\n    try:\n        pass\n    finally:\n        for x in y:\n            return 3",
    "def f():\n    try:\n        pass\n    except E:\n        return 1\n    else:\n        return 2",
    "try:\n    pass\nfinally:\n    x = 1 is 1",
    "for i in y:\n    try:\n        break\n    finally:\n        x = 1 is 2",
    "if 0:\n    x = 1 is 3",
    "x = '\\d'\nreturn 1 is 1",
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
