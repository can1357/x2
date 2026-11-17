# tier: 1
# features: py315, comprehensions, unpacking, exceptions
# expect: stdout
# Each comprehension kind reports a non-iterable or non-mapping element its own way.
def attempt(label, thunk):
    try:
        print(label, thunk())
    except Exception as exc:
        print(label, type(exc).__name__, exc)
attempt("list int", lambda: [*x for x in [[1], 2]])
attempt("list None", lambda: [*x for x in [None]])
attempt("set int", lambda: {*x for x in [3]})
attempt("gen int", lambda: list(*x for x in [4]))
attempt("dict int", lambda: {**x for x in [5]})
attempt("dict list", lambda: {**x for x in [[("a", 1)]]})
attempt("dict str", lambda: {**x for x in ["ab"]})
attempt("set unhashable", lambda: {*x for x in [[[1]]]})
# Elements already produced are discarded when a later item fails.
partial = []
def items():
    yield [1, 2]
    partial.append("second requested")
    yield 7
attempt("partial", lambda: [*x for x in items()])
print(partial)
# An exception from inside an iterable propagates unchanged.
def boom():
    yield 1
    raise ValueError("inner")
attempt("inner", lambda: [*x for x in [boom()]])
class BadKeys:
    def keys(self):
        raise KeyError("no keys")
attempt("bad keys", lambda: {**x for x in [BadKeys()]})
