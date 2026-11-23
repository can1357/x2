# tier: 6
# features: builtin_functions, builtins, attributes, setattr, print, vars, sorted, property
# expect: stdout
# `object.__setattr__(obj, name, value)` in hot loops: a trace stores directly, bypassing
# the class's own `__setattr__`; the store follows the class when a data descriptor
# appears, and the call's errors (non-str name, class receiver) stay the call's.


class Guarded:
    def __setattr__(self, name, value):
        raise AttributeError("guarded")


class Late:
    pass


def guarded():
    names = ["a", "b", "c"]
    g = Guarded()
    for i in range(3000):
        object.__setattr__(g, names[i % 3], i)
    return sorted(vars(g).items())


def late():
    seen = []
    values = []
    for i in range(3000):
        if i == 2000:
            Late.v = property(lambda self: -1, lambda self, value: seen.append(value))
        obj = Late()
        object.__setattr__(obj, "v", i)
        values.append(obj.v)
    return values[1998:2002], seen[:2], len(seen)


def errors():
    for i in range(3000):
        target = Late if i == 2999 else Late()
        try:
            object.__setattr__(target, "u" if i < 2998 else 3, i)
        except TypeError as e:
            print(i, type(e).__name__, e)


print(guarded())
print(*late())
errors()
