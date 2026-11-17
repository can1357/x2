# tier: 6
# features: importlib, pickle, cpython_suite
# expect: stdout
# One BuiltinImporter: builtins.__loader__, sys.meta_path[0] and
# _frozen_importlib.BuiltinImporter are the same class, so it pickles (test_xpickle).
import builtins, pickle, sys, _frozen_importlib, importlib.machinery

B = _frozen_importlib.BuiltinImporter
print(builtins.__loader__ is B, sys.meta_path[0] is B, importlib.machinery.BuiltinImporter is B)
print(sys.modules["sys"].__spec__.loader is B, B._ORIGIN)
for proto in range(pickle.HIGHEST_PROTOCOL + 1):
    print(proto, pickle.loads(pickle.dumps(B, proto)) is B,
          pickle.loads(pickle._dumps(B, proto)) is B)
print(B.find_spec("sys").origin, B.find_spec("os"))
