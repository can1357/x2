# tier: 3
# features: py315, lazy_import, uncaught
# expect: error: ModuleNotFoundError
# A lazily imported missing module fails only when first used, uncaught here.
import sys
lazy import uc_missing_module_abc
print("statement ok", "uc_missing_module_abc" in sys.lazy_modules)
def use():
    return uc_missing_module_abc.attr
print("calling use()")
use()
print("not reached")
