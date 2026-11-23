# tier: 6
# features: importlib
# expect: stdout
# Imports call the __init__, exec_module and get_code assigned to SourceFileLoader.
import _frozen_importlib_external
from _replace_helper import module_directory, replace, replaced_code, report

module_directory("mod_c", "mod_d", "mod_e", "mod_f")
SourceFileLoader = _frozen_importlib_external.SourceFileLoader

restore = replace(SourceFileLoader, "__init__", lambda name, path: name)
import mod_c
restore()
report("SourceFileLoader.__init__")

restore = replace(SourceFileLoader, "exec_module", lambda module: module.__name__)
import mod_d
restore()
report("SourceFileLoader.exec_module")
print(mod_d.VALUE)

own_get_code = SourceFileLoader.__dict__.get("get_code")
SourceFileLoader.get_code = replaced_code
import mod_e
if own_get_code is None:
    del SourceFileLoader.get_code
else:
    SourceFileLoader.get_code = own_get_code
report("SourceFileLoader.get_code")
print(mod_e.VALUE, SourceFileLoader.get_code is not replaced_code)
import mod_f
print(mod_f.VALUE)
