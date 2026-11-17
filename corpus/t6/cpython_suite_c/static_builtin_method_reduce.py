# tier: 6
# features: pickle, builtins_reduce, cpython_suite
# expect: stdout
# Static methods of builtin types (bytes.maketrans) report their type as m_self in repr and
# __reduce__ while __self__ stays None (test_xpickle test_c_methods).
import pickle

for f in (bytes.maketrans, bytearray.maketrans, str.maketrans):
    print(repr(f).split(" at ")[0], f.__self__, f.__module__, f.__qualname__)
    print(f.__reduce__())
    for proto in range(pickle.HIGHEST_PROTOCOL + 1):
        assert pickle.loads(pickle.dumps(f, proto)) == f
        assert pickle.loads(pickle._dumps(f, proto)) == f
print(pickle.loads(pickle.dumps(str.maketrans))("ab", "xy"))
print(repr(len), len.__reduce__(), repr(dict.fromkeys).split(" at ")[0])
