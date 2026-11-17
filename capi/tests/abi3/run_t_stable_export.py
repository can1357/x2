import sys

sys.path.insert(0, sys.argv[1])


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


import t_stable_export as m

show("module", lambda: (m.__name__, m.__doc__, m.__file__.endswith("t_stable_export.abi3.so")))
items = [1, 2]
show("describe", lambda: (m.describe(items), m.describe((1, 2, 3)), m.describe(3)))
items.extend("abc")
show("describe grown", lambda: m.describe(items))
