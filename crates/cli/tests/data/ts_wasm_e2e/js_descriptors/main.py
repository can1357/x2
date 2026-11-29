# RUN: --jit=on --jit-hotloop=4 --gc-verify %s

from props import obj, run, define, copy, keepPrototype, inherited
from gc import collect

assert type(obj) is dict
assert run(2000) == 4000
define()
collect()
assert obj["count"] == 0
assert run(2000) == 6000
assert obj["count"] == 2000
del obj["x"]
obj["x"] = 7
assert run(2000) == 14000
assert obj["count"] == 2000
assert copy()
keepPrototype()
obj.clear()
collect()
assert "marker" not in obj
assert inherited() == 42
