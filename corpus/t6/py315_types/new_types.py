# tier: 6
# features: py315, types
# expect: stdout
# New names in types: LazyImportType, FrameLocalsProxyType.
import types, sys
print(types.LazyImportType.__name__, types.FrameLocalsProxyType.__name__)
print(sorted(n for n in dir(types) if n.endswith("Type") and n[0].isupper())[-12:])
def frame_locals():
    x = 1
    proxy = sys._getframe().f_locals
    proxy["x"] = 5
    return type(proxy) is types.FrameLocalsProxyType, x, sorted(proxy.keys())
print(frame_locals())
print(type(sys._getframe().f_locals) is dict)
lazy import fractions as fr
def peek():
    return type(globals()["fr"]) is types.LazyImportType
print(peek(), fr.Fraction(1, 3), peek())
print(isinstance(types.LazyImportType, type), types.LazyImportType.resolve.__doc__)
