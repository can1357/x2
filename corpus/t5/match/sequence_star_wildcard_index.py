# tier: 5
# features: match, patterns, cpython_suite
# expect: stdout
# CPython's codegen reads the items around a `*_` by index (len - k after the star) and
# fetches nothing for wildcard-only patterns, so a Sequence that iterates forever matches.
import collections.abc

log = []

class Seq(collections.abc.Sequence):
    def __getitem__(self, i):
        log.append(i)
        if i >= 1000:
            raise IndexError(i)
        return i
    def __len__(self):
        log.append("len")
        return 42

match Seq():
    case [x, *_, y]:
        print("first/last", x, y)
print(log)

class NoItems(collections.abc.Sequence):
    __getitem__ = None
    def __len__(self):
        return 3

for subject in (NoItems(), [1, 2, 3], (1,)):
    match subject:
        case [_, _]:
            print("two")
        case [*_]:
            print("any length", len(subject))

log.clear()
match Seq():
    case [a, b, *_, c, d]:
        print(a, b, c, d)
print(log)

log.clear()
match Seq():
    case [_, *_, _]:
        print("wildcards only")
print(log)

match [1, 2, 3, 4]:
    case [1, *rest, 4]:
        print("named star", rest)
match (5,):
    case [x, *_, y]:
        print("unreachable")
    case [x, *_]:
        print("one", x)
