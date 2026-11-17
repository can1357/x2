# tier: 6
# features: py315, sys, lazy_import
# expect: stdout
# New sys attributes in 3.15.
import sys
info = sys.abi_info
print(type(info).__name__, sorted(vars(info)))
print(info.pointer_bits in (32, 64), info.byteorder == sys.byteorder, type(info.debug).__name__, type(info.free_threaded).__name__)
print(type(sys.lazy_modules).__name__, all(isinstance(m, str) for m in sys.lazy_modules))
print(sys.get_lazy_imports(), sys.get_lazy_imports_filter())
print(hasattr(sys, "_clear_type_descriptors"))
for name in ("abi_info", "lazy_modules", "get_lazy_imports", "set_lazy_imports",
             "get_lazy_imports_filter", "set_lazy_imports_filter"):
    print(name, hasattr(sys, name))
print(sys.flags.lazy_imports if hasattr(sys.flags, "lazy_imports") else "no flag")
print(sys.implementation.name == sys.implementation.name, sys.version_info[:2])
lazy import colorsys
print("colorsys" in sys.lazy_modules)
colorsys.rgb_to_hls
print("colorsys" in sys.lazy_modules, "colorsys" in sys.modules)
