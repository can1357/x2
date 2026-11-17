# tier: 6
# features: sysconfig
# expect: stdout
import _sysconfig
import sys

print(_sysconfig.__doc__)
print(sorted(name for name in dir(_sysconfig) if not name.startswith("__")))
first = _sysconfig.config_vars()
print(first)
first["Py_DEBUG"] = 1
print(_sysconfig.config_vars(), _sysconfig.config_vars() is first)
print(_sysconfig.config_vars.__doc__)
print(_sysconfig.config_vars.__text_signature__)
print("_sysconfig" in sys.builtin_module_names)
try:
    _sysconfig.config_vars(1)
except TypeError as exc:
    print(exc)
