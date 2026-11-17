# tier: 1
# features: py315, frozendict, exceptions
# expect: stdout
# Every way of mutating a frozendict fails.
fd = frozendict(a=1)
def attempt(label, thunk):
    try:
        thunk()
        print(label, "succeeded")
    except Exception as exc:
        print(label, type(exc).__name__, exc)
def setitem():
    fd["a"] = 2
def delitem():
    del fd["a"]
def setattr_():
    fd.extra = 1
def augmented():
    fd["a"] += 1
attempt("setitem", setitem)
attempt("delitem", delitem)
attempt("setattr", setattr_)
attempt("augmented", augmented)
attempt("update", lambda: fd.update(b=2))
attempt("pop", lambda: fd.pop("a"))
attempt("clear", lambda: fd.clear())
attempt("setdefault", lambda: fd.setdefault("z", 0))
attempt("dict.__setitem__", lambda: dict.__setitem__(fd, "a", 3))
attempt("dict.update", lambda: dict.update(fd, {"q": 1}))
print(fd)
# Mutable values inside stay mutable.
holder = frozendict(items=[])
holder["items"].append(1)
print(holder)
