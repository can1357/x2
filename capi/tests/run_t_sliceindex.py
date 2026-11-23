import sys

sys.path.insert(0, sys.argv[1])
import t_sliceindex as m


class Index:
    def __init__(self, value):
        self.value = value

    def __index__(self):
        if isinstance(self.value, BaseException):
            raise self.value
        return self.value


class IntSub(int):
    pass


cases = [
    0, 7, -3, True, IntSub(9), 2**62, 2**63, -(2**63), -(2**63) - 1, 10**40, -(10**40),
    Index(5), Index(-(10**30)), Index(KeyError("k")), Index("no"), None, "a", 1.5, [], object(),
]
for not_none in (False, True):
    for case in cases:
        label = f"Index({case.value!r})" if isinstance(case, Index) else repr(case)
        if type(case) is object:
            label = "object()"
        try:
            print(not_none, label, "->", m.index(case, not_none))
        except Exception as error:
            print(not_none, label, "!!", type(error).__name__, error)
