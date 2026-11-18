# tier: 6
# features: annotations, cpython_suite
# expect: stdout
# A function's `__annotate__` is named after the function (`Outer.method.__annotate__`);
# setting a class's `__annotations__` updates the one the class body stored; a module's
# `__annotations__` read while it still executes is not cached (test_type_annotations).
import os
import sys
import tempfile

code = """
def f() -> None:
    def nested() -> None: pass
    return nested
class Outer:
    x: int
    def method(self, x: int):
        pass
    async def coro(self) -> int:
        pass
"""
ns = {}
exec(code, ns)
print(ns["Outer"].method.__annotate__.__qualname__, ns["f"].__annotate__.__qualname__,
      ns["f"]().__annotate__.__qualname__, ns["Outer"].__annotate__.__qualname__,
      ns["Outer"].coro.__annotate__.__qualname__)
for future in ("", "from __future__ import annotations\n"):
    ns = {}
    exec(future + "class f:\n    x: int\n", ns)
    cls = ns["f"]
    print(cls.__annotations__)
    cls.__annotations__ = {"x": str}
    print(cls.__annotations__, "__annotations_cache__" in cls.__dict__)
    del cls.__annotations__
    try:
        cls.__annotations__
        print("annotations after del:", cls.__annotations__)
    except AttributeError as exc:
        print("AttributeError", exc)

with tempfile.TemporaryDirectory() as root:
    package = os.path.join(root, "partialpkg")
    os.mkdir(package)
    open(os.path.join(package, "__init__.py"), "w").close()
    with open(os.path.join(package, "a.py"), "w") as f:
        f.write("v1: int\n\nfrom . import b\n\nv2: int\n")
    with open(os.path.join(package, "b.py"), "w") as f:
        f.write("from . import a\n\nannos = a.__annotations__\n")
    sys.path.insert(0, root)
    from partialpkg import a, b
    print(a.__annotations__, b.annos)
    sys.path.remove(root)
