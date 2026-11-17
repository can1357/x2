import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_borrowed as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


show("store then release", lambda: m.store_then_release())
show("borrowed items", lambda: m.borrowed_items([[1, 2], ("t", 3), 2.5, "last"], {"key": {"v": 1}}))
show("borrowed missing key", lambda: m.borrowed_items([[0], (None,)], {}))
show("fast list", lambda: m.iterate_fast([1, "a", 2.5, (3,)]))
show("fast tuple", lambda: m.iterate_fast((1, 2, 3)))
show("fast generator", lambda: m.iterate_fast(x * x for x in range(4)))
show("fast error", lambda: m.iterate_fast(5))


class Payload:
    def __init__(self, n):
        self.n = n

    def __repr__(self):
        return f"Payload({self.n})"


m.keep(Payload(1))
for _ in range(3):
    gc.collect()
show("kept across collections", lambda: m.get_kept())
m.keep([Payload(2), {"k": Payload(3)}])
junk = [[i] * 10 for i in range(1000)]
del junk
gc.collect()
show("kept container", lambda: m.get_kept())
show("occurred type", lambda: m.occurred_type())
show("tuple in place", lambda: m.build_tuple_inplace(6))
