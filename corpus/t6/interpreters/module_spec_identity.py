# tier: 6
# features: py315, interpreters, importlib, pickle
# expect: stdout
# One ModuleSpec class: built-in modules' specs are _frozen_importlib.ModuleSpec instances, so
# they pickle and cross interpreters (CPython's test_interpreters test_modified_arg).
import builtins
import importlib.machinery
import pickle
import sys

import _frozen_importlib
import _interpreters

S = _frozen_importlib.ModuleSpec
print(type(builtins.__spec__) is S, importlib.machinery.ModuleSpec is S)
print(type(sys.__spec__) is S, type(pickle.__spec__) is S)
spec = pickle.loads(pickle.dumps(builtins.__spec__))
print(type(spec) is S, spec.name, spec.origin, spec == builtins.__spec__)
made = S('demo', None, origin='here', is_package=True)
print(made, made.submodule_search_locations, made.parent, made.has_location)
print(pickle.loads(pickle.dumps(made)).origin)
interp = _interpreters.create()
result, info = _interpreters.call(interp, len, (vars(builtins),))
print(result == len(vars(builtins)), info)
_interpreters.destroy(interp)
