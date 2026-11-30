# tier: 1
# features: functions, keywords, loops
# expect: stdout
# Every way a parameter of a keyword-only and **kwargs signature gets its value, in hot loops.


def loads(s, *, cls=None, hook=None, parse_float=None, parse_int=None, **kw):
    kw["seen"] = len(kw)
    return (s, cls, hook, parse_float, parse_int, sorted(kw.items()))


def mixed(a, b=2, /, c=3, *args, d, e=5, **kw):
    return (a, b, c, args, d, e, sorted(kw.items()))


def required(s, *, key):
    return (s, key)


out = []
for i in range(300):
    out.append(loads(i))
    out.append(loads(i, hook=i))
    out.append(loads(i, parse_int=int, cls=dict))
    out.append(loads(i, other=i))
    out.append(mixed(i, d=0))
    out.append(mixed(i, 1, c=9, d=0, e=1))
    out.append(mixed(i, 1, 2, 3, 4, d=0))
    out.append(mixed(i, a=1, d=0))
    out.append(required(i, key=i))
print(out[:9])
print(out[-9:])
print(len(out))

# The **kwargs dict is fresh on every call.
print([loads(i)[5] for i in range(3)])

# A keyword equal to a parameter's name but another string object.
name = "".join(["h", "o", "o", "k"])
print(loads(1, **{name: 2}))
