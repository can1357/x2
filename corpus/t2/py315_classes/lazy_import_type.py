# tier: 2
# features: py315, lazy_import, type
# expect: stdout
# types.LazyImportType describes the proxy objects created by 'lazy import'.
import types
T = types.LazyImportType
print(T, T.__name__, T.__module__, T.__qualname__)
print(sorted(n for n in vars(T) if not n.startswith("_")))
try:
    class Sub(T):
        pass
except TypeError as exc:
    print("TypeError", exc)
try:
    T()
except TypeError as exc:
    print("TypeError", type(exc).__name__)
lazy import textwrap
def inspect_proxy():
    # A local variable holding the proxy is not reified by reading it.
    proxy = globals()["textwrap"]
    print(type(proxy) is T, isinstance(proxy, T), repr(proxy))
    resolved = proxy.resolve()
    print(type(resolved).__name__, resolved.__name__, resolved is proxy.resolve())
    print(type(globals()["textwrap"]) is T)
    return resolved
resolved = inspect_proxy()
textwrap
print(type(globals()["textwrap"]) is T, textwrap is resolved)
print(types.FrameLocalsProxyType.__name__)
def f():
    import sys
    return type(sys._getframe().f_locals) is types.FrameLocalsProxyType
print(f())
