# modules: t_specmeta
# x2-only: CPython 3.15 refuses an unrequested metaclass with a custom tp_new (ADR 0178)
import gc
import sys
from collections.abc import Mapping

sys.path.insert(0, sys.argv[1])
import t_specmeta as m

# pyarrow's `cdef class KeyValueMetadata(_Metadata, Mapping)` through Cython's type-spec path:
# the type is an instance of `type`, as the static type CPython builds of Cython make.
for how in ("with_bases", "module_and_spec", "metaclass"):
    cls = m.make(how, (m.Base, Mapping))
    assert type(cls) is type, type(cls)
    assert [c.__name__ for c in cls.__mro__] == [
        "KeyValue", "Base", "Mapping", "Collection", "Sized", "Iterable", "Container", "object"
    ], cls.__mro__
    kv = cls({"a": 1, "b": 2})
    assert isinstance(kv, Mapping) and isinstance(kv, cls) and issubclass(cls, Mapping)
    assert not isinstance({}, cls) and not issubclass(dict, cls)
    assert kv["a"] == 1 and len(kv) == 2 and sorted(kv) == ["a", "b"]
    assert sorted(kv.keys()) == ["a", "b"] and sorted(kv.items()) == [("a", 1), ("b", 2)]
    assert kv.get("c", 3) == 3 and "b" in kv and kv == {"a": 1, "b": 2}

    class Sub(cls):
        pass

    assert type(Sub) is type and dict(Sub({"z": 0})) == {"z": 0}

    class Both(cls, Mapping):
        pass

    assert type(Both).__name__ == "ABCMeta" and Both({"y": 1})["y"] == 1
    del kv, Sub, Both
    gc.collect()
print("ok")
