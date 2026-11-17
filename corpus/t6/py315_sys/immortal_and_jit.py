# tier: 6
# features: py315, sys
# expect: stdout
# sys._is_immortal (PEP 683 immortals) and the shape of the sys._jit namespace.
# The JIT queries return bools whose values depend on the build and flags, so only
# their types are printed; reference counts themselves are not compared (PLAN §3.2).
import sys
immortal = [None, True, False, Ellipsis, NotImplemented, 0, 1, -5, 256, (), "", b"", int, type, object]
print([sys._is_immortal(value) for value in immortal])
ordinary = [[], {}, object(), 10**30, 2**46, 1.5, "not interned " * 3, (1, [2]), lambda: 0]
print([sys._is_immortal(value) for value in ordinary])
class Plain:
    pass
print(sys._is_immortal(Plain), sys._is_immortal(Plain()))
for bad in ((), (1, 2)):
    try:
        sys._is_immortal(*bad)
    except TypeError as exc:
        print("TypeError", exc)
print(sys._is_immortal.__doc__.splitlines()[0])
jit = sys._jit
print(type(jit).__name__, jit.__name__, sorted(n for n in dir(jit) if not n.startswith("__")))
for name in ("is_available", "is_enabled", "is_active"):
    print(name, type(getattr(jit, name)()).__name__)
try:
    jit.is_enabled(1)
except TypeError as exc:
    print("TypeError", exc)
print("getrefcount" in dir(sys), "_is_immortal" in dir(sys), "_jit" in dir(sys))
