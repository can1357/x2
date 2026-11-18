import sys

sys.path.insert(0, sys.argv[1])


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


import t_stable_abi3t as m

show("module", lambda: (m.__name__, m.__doc__, m.__file__.endswith("t_stable_abi3t.abi3t.so")))
show("add", lambda: (m.add(2, 3), m.add("a", "b"), m.add([1], [2])))
show("add error", lambda: m.add(1, "x"))
show("describe", lambda: (m.describe([1, 2, 3]), m.describe("abcd"), m.describe({})))
show("describe error", lambda: m.describe(None))
show("guarded_repr", lambda: m.guarded_repr({"k": (1, 2)}))
