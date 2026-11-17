# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# CPython's second-pass parameter rules (invalid_parameters, invalid_star_etc,
# invalid_kwds, invalid_default) for def and lambda (test_syntax).
cases = [
    "def f(/, a): pass", "def f(a, /, /, b): pass", "def f(a, /, a1=1, /, b): pass",
    "def f(a=1, /, /, *b, /, c): pass", "def f(a, *b, c, /, d): pass",
    "def f(a=1, /*, b): pass", "def f(a, *a, b, **c, d): pass", "def f(a, **c, d=4): pass",
    "def f(a, **c, *d): pass", "def f(**c, **d): pass", "def f(a=1, /, **b, /, c): pass",
    "def f(*b, *d): pass", "def f(a, *b, c, *d, *e, c): pass", "def f(a, b, /, c, *b, c, *d, **e): pass",
    "def f(x, (y, z), w): pass", "def f((x, y)): pass", "def f(a=1, b): pass",
    "def f(a=): pass", "def f(*): pass", "def f(*, **k): pass", "def f(*a=1): pass",
    "def f(**k=1): pass", "def f(a, /, b=1, c): pass",
    "lambda /, a: 0", "lambda a, /, /, b: 0", "lambda a, *b, c, /, d: 0", "lambda a=1, /*, b: 0",
    "lambda a, **c, d: 0", "lambda *b, *d: 0", "lambda x, (y, z), w: 0", "lambda (x, y): 0",
    "lambda *: 0", "lambda *, **k: 0", "lambda a=, b: 0",
]

for src in cases:
    for mode in ("exec", "single"):
        try:
            compile(src, "<case>", mode)
            print("ok   ", mode, repr(src))
        except SyntaxError as exc:
            print(type(exc).__name__, mode, repr(src), "|", exc.msg,
                  exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
