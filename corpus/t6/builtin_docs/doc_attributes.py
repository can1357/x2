# tier: 6
# features: builtins, introspection, docstrings
# expect: stdout
# __doc__ and __text_signature__ of builtin types, functions and descriptors, without help().
samples = {
    "len": len,
    "divmod": divmod,
    "list.append": list.append,
    "[].append": [].append,
    "dict.fromkeys": dict.fromkeys,
    "dict.__dict__['fromkeys']": dict.__dict__["fromkeys"],
    "str.maketrans": str.maketrans,
    "str.__dict__['maketrans']": str.__dict__["maketrans"],
    "int.__add__": int.__add__,
    "(1).__add__": (1).__add__,
    "object.__repr__": object.__repr__,
    "int.__new__": int.__new__,
    "bool.bit_length": bool.bit_length,
    "int.real": int.real,
    "complex.real": complex.real,
    "slice.start": slice.start,
    "property.fget": property.fget,
    "BaseException.args": BaseException.args,
    "StopIteration.value": StopIteration.value,
    "type.__dict__['__doc__']": type.__dict__["__doc__"],
}
for label, value in samples.items():
    print(label, repr(value.__doc__), repr(getattr(value, "__text_signature__", "-")))
for cls in (object, int, bool, float, str, list, dict, range, enumerate, zip, map, super,
            BaseException, ValueError, type(None)):
    print(cls.__name__, repr(cls.__text_signature__), repr((cls.__doc__ or "").splitlines()[:2]))
print(int.__dict__["__doc__"] == int.__doc__, enumerate.__dict__["__doc__"] == enumerate.__doc__)
