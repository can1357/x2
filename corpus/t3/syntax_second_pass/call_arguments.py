# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# invalid_kwarg, invalid_starred_expression* and invalid_arguments for calls and class
# bases (test_syntax).
cases = [
    "f(lambda x: x[0] = 3)", "f(x()=2)", "f(a or b=1)", "f(x.y=1)", "f((x)=2)",
    "f(True=1)", "f(False=1)", "f(None=1)", "f(a=)", "f(a, b, c=)", "f(a, b, c=, d)",
    "f(*args=[0])", "f(a, b, *args=[0])", "f(**kwargs={'a': 1})", "f(a, *b, **kwargs={'a': 1})",
    "f(x, *)", "f(**x, *)", "f(x, *:)", "f(x = 5, *)", "f(**x, *y)", "f(key=1, value)",
    "f(**k, value)", "f(x for x in y, 1)", "f(1, x for x in y)", "f(a=1 for x in y)",
    "class C(x for x in L): pass", "class C(a=1, b): pass", "f(*a if b else c)",
    "A[*(1:2)]", "A[*:]", "A[*]", "del A[*(1:2)]",
]

for src in cases:
    for mode in ("exec", "single"):
        try:
            compile(src, "<case>", mode)
            print("ok   ", mode, repr(src))
        except SyntaxError as exc:
            print(type(exc).__name__, mode, repr(src), "|", exc.msg,
                  exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
