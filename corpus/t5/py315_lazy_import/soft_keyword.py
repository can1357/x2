# tier: 5
# features: py315, lazy_import, soft_keyword
# expect: stdout
# 'lazy' is a soft keyword: it stays usable as an ordinary identifier.
lazy = "a variable"
print(lazy)
def lazy_fn(lazy=1):
    return lazy * 2
print(lazy_fn(), lazy_fn(lazy=4))
class lazy_cls:
    lazy = "class attr"
print(lazy_cls.lazy)
lazy = [1, 2, 3]
print(lazy[0], lazy[-1], len(lazy))
match lazy:
    case [lazy, *rest]:
        print("matched", lazy, rest)
lazy = {"import": 1}
print(lazy["import"])
def lazy(x):
    return f"lazy({x})"
print(lazy("call"), lazy.__name__)
import types
ns = types.SimpleNamespace(lazy=5)
print(ns.lazy)
print([lazy for lazy in range(3)], lazy("again"))
import keyword
print("lazy" in keyword.kwlist, "lazy" in keyword.softkwlist, sorted(keyword.softkwlist))
lazy import json as lazy
print(type(globals()["lazy"]).__name__, lazy.dumps([1]))
