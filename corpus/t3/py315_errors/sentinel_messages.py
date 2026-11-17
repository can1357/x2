# tier: 3
# features: py315, sentinel, exceptions
# expect: stdout
# Error messages produced by sentinel().
def attempt(label, thunk):
    try:
        print(label, repr(thunk()))
    except Exception as exc:
        print(label, type(exc).__name__, exc)
attempt("none", lambda: sentinel())
attempt("int", lambda: sentinel(1))
attempt("bytes", lambda: sentinel(b"x"))
attempt("two", lambda: sentinel("a", "b"))
attempt("kw", lambda: sentinel(name="x"))
attempt("ok", lambda: sentinel("ok"))
attempt("call", lambda: sentinel("s")())
attempt("lt", lambda: sentinel("a") < sentinel("b"))
attempt("add", lambda: sentinel("a") + 1)
attempt("len", lambda: len(sentinel("a")))
attempt("iter", lambda: iter(sentinel("a")))
attempt("or int", lambda: sentinel("a") | 1)
attempt("str subclass name", lambda: sentinel(type("S", (str,), {})("named")))
