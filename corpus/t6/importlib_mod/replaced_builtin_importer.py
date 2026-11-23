# tier: 6
# features: importlib
# expect: stdout
# Imports of built-in modules call the create_module and exec_module assigned to
# BuiltinImporter; assigning a get_code wrapper to it (as import-hook libraries do) is allowed.
import _frozen_importlib
import sys
from _replace_helper import replace, report

BuiltinImporter = _frozen_importlib.BuiltinImporter
restore_first = replace(BuiltinImporter, "create_module", lambda spec: spec.name, True)
restore_second = replace(BuiltinImporter, "exec_module", lambda module: module.__name__, True)
sys.modules.pop("_symtable", None)
import _symtable
restore_first()
restore_second()
report("BuiltinImporter")
print(_symtable.__name__, _symtable.__loader__ is BuiltinImporter)

own_get_code = BuiltinImporter.__dict__["get_code"]
original_code = BuiltinImporter.get_code
BuiltinImporter.get_code = lambda fullname: original_code(fullname)
sys.modules.pop("_string", None)
import _string
print(_string.__name__, BuiltinImporter.get_code("_string"))
BuiltinImporter.get_code = own_get_code
print(BuiltinImporter.get_code("_string"))
