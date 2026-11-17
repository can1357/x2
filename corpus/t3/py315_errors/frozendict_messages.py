# tier: 3
# features: py315, frozendict, exceptions
# expect: stdout
# Error messages produced by frozendict operations.
def attempt(label, thunk):
    try:
        print(label, thunk())
    except Exception as exc:
        print(label, type(exc).__name__, exc)
fd = frozendict(a=1)
attempt("key", lambda: fd["b"])
attempt("unhashable key", lambda: fd[[1]])
attempt("unhashable value", lambda: hash(frozendict(k=[1])) == 0)
attempt("nested unhashable", lambda: hash(frozendict(k=frozendict(j={}))) == 0)
attempt("ctor int", lambda: frozendict(5))
attempt("ctor bad seq", lambda: frozendict([1, 2]))
attempt("ctor short", lambda: frozendict(["a"]))
attempt("ctor two", lambda: frozendict({}, {}))
attempt("ctor key", lambda: frozendict({}, **{"a": 1}))
attempt("or", lambda: fd | [("b", 2)])
attempt("lt", lambda: fd < fd)
attempt("add", lambda: fd + fd)
attempt("mul", lambda: fd * 2)
attempt("fromkeys", lambda: frozendict.fromkeys(5))
attempt("get", lambda: fd.get())
attempt("get3", lambda: fd.get(1, 2, 3))
attempt("getitem none", lambda: fd[None])
attempt("bool", lambda: not frozendict())
attempt("iter mutate", lambda: [k for k in fd])
attempt("class getitem", lambda: frozendict[int, str, float])
