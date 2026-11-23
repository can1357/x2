# tier: 6
# features: importlib
# expect: stdout
# get_code assigned to one source loader instance, as import-hook libraries do, is what its
# exec_module runs: through the import statement and when called directly.
import _frozen_importlib_external
import sys
from _replace_helper import module_directory, replaced_code, report

directory = module_directory("mod_g", "mod_h")
PathFinder = _frozen_importlib_external.PathFinder


class PatchingFinder:
    @classmethod
    def find_spec(cls, name, path=None, target=None):
        if name != "mod_g":
            return None
        spec = PathFinder.find_spec(name, path, target)
        spec.loader.get_code = lambda fullname: replaced_code(spec.loader, fullname)
        return spec


sys.meta_path.insert(0, PatchingFinder)
import mod_g
sys.meta_path.remove(PatchingFinder)
report("import")
print(mod_g.VALUE, type(mod_g.__loader__).__name__)

spec = PathFinder.find_spec("mod_h", [directory])
spec.loader.get_code = lambda fullname: replaced_code(spec.loader, fullname)
module = type(sys)("mod_h")
spec.loader.exec_module(module)
report("exec_module")
print(module.VALUE)
del spec.loader.get_code
spec.loader.exec_module(module)
print(module.VALUE)
