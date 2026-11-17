# tier: 3
# features: py315, syntaxerror
# expect: stdout
# SyntaxError messages that changed wording in 3.15.
cases = [
    "def f(a, a): pass",
    "def f(a, *, a): pass",
    "lambda a, a: 0",
    "def f(a, **a): pass",
    "def f[T, T](): pass",
    "class C[T, T]: pass",
    "async def f(x, x): pass",
]
for src in cases:
    try:
        compile(src, "<case>", "exec")
        print("ok   ", src)
    except SyntaxError as exc:
        print("error", src, "|", exc.msg, exc.lineno, exc.offset)
