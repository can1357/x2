# tier: 1
# features: py315, frozendict, operators
# expect: stdout
# '|' builds a new mapping; the left operand decides the result type.
fd = frozendict(a=1, b=2)
print(fd | {"b": 20, "c": 3}, type(fd | {"c": 3}).__name__)
print({"c": 3, "a": 0} | fd, type({"c": 3} | fd).__name__)
print(fd | frozendict(z=0), type(fd | frozendict()).__name__)
print(fd | {}, (fd | {}) == fd)
# '|=' on a name holding a frozendict rebinds it to a new object.
alias = fd
g = fd
g |= {"x": 9}
print(g, alias, g is fd, alias is fd)
# '|=' on a dict accepts a frozendict operand.
d = {"x": 0}
d |= fd
print(d)
for bad in (1, [("a", 1)], None):
    try:
        fd | bad
    except TypeError as exc:
        print("TypeError", exc)
try:
    [("a", 1)] | fd
except TypeError as exc:
    print("TypeError", exc)
print(fd.__or__(5), fd.__ror__({"r": 1}), type(fd.__ror__({})).__name__)
# 'in' tests keys only.
print("a" in fd, 1 in fd, ("a", 1) in fd.items(), 2 in fd.values())
