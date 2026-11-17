# x2-only: CPython loads version-specific binaries under a stable-ABI name; x2 refuses them.
# modules: t_stable_unstable, t_stable_unstable_export
import sys

sys.path.insert(0, sys.argv[1])
arch = sys.implementation._multiarch

for name in ["t_stable_unstable", "t_stable_unstable_export"]:
    try:
        __import__(name)
    except ImportError as error:
        expected = (name + ": Py_mod_abi does not declare the stable ABI (PyABIInfo_STABLE) in a"
                    " stable-ABI (abi3) file: x2 loads version-specific extension modules only"
                    " when they are built against its own headers (x2-315-" + arch + ")")
        assert str(error) == expected, str(error)
        assert name not in sys.modules
        print(name, "refused")
    else:
        raise AssertionError(name + " was loaded")
