# tier: 6
# features: typing, types, cpython_suite
# expect: stdout
# typing.Union deduplicates hashable arguments by hash (unhashable ones by ==), hashes as the
# frozenset of them, and is not iterable; __annotations__ lists positional-only parameters
# first (3.15); sys.exit(tuple) takes the tuple as arguments; frozenset subclasses without
# __init__ refuse keywords (test_types, test_typing, test_sys, test_set).
import sys

def show(label, thunk):
    try:
        print(label, repr(thunk()))
    except (TypeError, ZeroDivisionError) as error:
        print(label, type(error).__name__, error)

class BadType(type):
    def __eq__(self, other):
        return 1 / 0
bt, bt2 = BadType("bt", (), {}), BadType("bt2", (), {})
show("int|bt", lambda: (int | bt).__args__ == (int, bt))
show("eq", lambda: (int | bt) == (int | bt2))
show("bt|bt2", lambda: bt | bt2)
is_hashable = False
class UnhashableMeta(type):
    def __hash__(self):
        if is_hashable:
            return 1
        raise TypeError("not hashable")
class A(metaclass=UnhashableMeta): ...
class B(metaclass=UnhashableMeta): ...
union = A | B
show("args", lambda: union.__args__ == (A, B))
show("hash1", lambda: hash(union) == 0)
is_hashable = True
show("hash2", lambda: hash(union) == 0)
show("dedup", lambda: (int | str | int | None | None).__args__)
show("hash eq", lambda: hash(int | str) == hash(str | int))
show("iter", lambda: iter(str | int))
def f(positional: int, /, normal: str, *args: bytes, kwarg: float, **kwargs: complex) -> None:
    pass
show("annotations", lambda: list(f.__annotations__))
for status in ((42,), (), ("msg", 1), 3):
    try:
        sys.exit(status)
    except SystemExit as error:
        print("exit", repr(status), repr(error.code), error.args)
class FS(frozenset):
    pass
class FSInit(frozenset):
    def __init__(self, *args, **kwargs):
        pass
show("FS kw", lambda: FS(sequence=()))
show("FSInit kw", lambda: sorted(FSInit([1, 2], sequence=())))
