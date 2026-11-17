import gc
import sys

sys.path.insert(0, sys.argv[1])


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


import t_stable_legacy as m

show("module", lambda: (m.__name__, m.__doc__, m.STYLE, hex(m.LIMITED_API)))
show("file", lambda: m.__file__.endswith("t_stable_legacy.abi3.so"))
show("loader", lambda: type(m.__spec__.loader).__name__)


def grow(items):
    items.append("a")
    items.extend(["b", "c"])
    return items


show("list sizes", lambda: m.list_sizes(grow))
show("tuple size", lambda: (m.tuple_size(()), m.tuple_size((1, 2, 3))))
show("tuple size error", lambda: m.tuple_size([1]))

value = object()
for _ in range(1000):
    assert m.legacy_refs(value) is value
text = "legacy" * 3
show("legacy refs", lambda: (m.legacy_refs(text) is text, m.legacy_refs(None), m.legacy_refs(12)))
gc.collect()
show("after collect", lambda: m.legacy_refs([1, 2]))

show("types", lambda: [m.types(x) for x in ([], 3, True, "s", None, {}, type("D", (dict,), {})())])
show("parse", lambda: m.parse("hello", 5, b"xyz"))
show("parse kw", lambda: m.parse(text="t", data=b""))
show("parse error", lambda: m.parse("bad", -1))
show("parse type error", lambda: m.parse(1))
show("error class", lambda: (m.LegacyError.__module__, m.LegacyError.__mro__[1].__name__))
show("call", lambda: m.call(lambda *args: sum(args), 1, 2, 3))
show("call raises", lambda: m.call(int, "x"))

del sys.modules["t_stable_legacy"]
import t_stable_legacy as again

show("reimport", lambda: (again is m, again.STYLE, again.list_sizes(grow)))

import ctypes
from pathlib import Path

lines = Path(__file__).with_name("stable_abi.txt").read_text(encoding="utf-8").splitlines()
names = [line for line in lines if line and not line.startswith("#")]


def resolves(name):
    try:
        ctypes.pythonapi[name]
    except AttributeError:
        return False
    return True


show("stable ABI symbols", lambda: (len(names), [name for name in names if not resolves(name)]))
