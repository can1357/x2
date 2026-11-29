# RUN: %s

import builtins, importlib.machinery
import ts_mod

assert type(ts_mod.obj) is dict, type(ts_mod.obj)
assert list(ts_mod.obj.keys()) == ["a", "b"]
assert ts_mod.obj["a"] == 1

# A cached global lookup must follow this dict's replacement storage, not its old slots.
import types
def read_a():
    return a
peer = ts_mod.pair(40, 2)
original = peer.copy()
load = types.FunctionType(read_a.__code__, peer)
for _ in range(100):
    assert load() == 40
peer["a"] = 41
assert load() == 41
peer[0] = "extra"
peer["a"] = 42
assert load() == 42
assert list(peer.items()) == [("a", 42), ("b", 2), (0, "extra")]
assert original == {"a": 40, "b": 2} and ts_mod.obj["a"] == 1
assert type(ts_mod.arr) is list and ts_mod.arr == [1, 2, 3]
assert isinstance(ts_mod.proto_obj, dict) and list(ts_mod.proto_obj.keys()) == []
assert ts_mod.proto_p == 9

assert ts_mod.add(2, 3) == 5
c = ts_mod.Counter(10)
assert c.bump(5) == 15 and c.start == 15

assert ts_mod.sqrt9 == 3
assert ts_mod.helped == 42
assert ts_mod.boxed == 6
assert "bad" in ts_mod.caught_msg, ts_mod.caught_msg

assert not hasattr({}, "hasOwnProperty")
assert not hasattr([], "push")
assert not hasattr("abc", "charCodeAt")
assert not hasattr(builtins, "console")
assert not hasattr(builtins, "Math")
assert importlib.machinery.SOURCE_SUFFIXES == [".py"], importlib.machinery.SOURCE_SUFFIXES
assert {"a": 1, "b": 2} == ts_mod.obj and [1, 2] + [3] == ts_mod.arr
# STDOUT: interop ok
print("interop ok")
