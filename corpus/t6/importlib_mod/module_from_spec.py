# tier: 6
# features: importlib
# expect: stdout
import importlib.util, sys
source = "VALUE = 41\ndef bump():\n    return VALUE + 1\n"
spec = importlib.util.spec_from_loader("in_memory_mod", loader=None)
module = importlib.util.module_from_spec(spec)
exec(source, module.__dict__)
print(module.__name__, module.VALUE, module.bump(), module.__spec__.name)
sys.modules["in_memory_mod"] = module
import in_memory_mod
print(in_memory_mod is module)
from in_memory_mod import bump
print(bump())
del sys.modules["in_memory_mod"]
try:
    import in_memory_mod as again
except ModuleNotFoundError as error:
    print("ModuleNotFoundError:", error)
print(importlib.util.find_spec("json").name, importlib.util.find_spec("no_such_module_x"))
