# tier: 6
# features: frozendict, dict
# expect: stdout
# frozendict | with an empty exact operand returns the other operand itself
# (test_dict.FrozenDictTests.test_merge).
class FrozenDict(frozendict):
    pass


fd = frozendict(x=1, y=2)
r1, r2, r3 = fd | frozendict(), fd | {}, frozendict() | fd
print(r1 is fd, r2 is fd, r3 is fd)
print(fd | frozendict(z=3), frozendict(x=1) | dict(y=2))
sub = FrozenDict(x=1)
print(type(sub | {}).__name__, sub | {} == sub, type(frozendict() | sub).__name__)
print(type({} | fd).__name__, frozendict() | {} == frozendict())
a, b = frozendict({"a": 1}), frozendict({"b": 2})
print(hash(a | b) == hash(frozendict({"a": 1, "b": 2})))
