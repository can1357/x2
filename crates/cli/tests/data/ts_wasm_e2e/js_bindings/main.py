# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --jit-hotloop=3 %s
# RUN: --baseline=always %s

import binding_user as user
import binding_source as source

assert user.tdzRead and user.tdzWrite and user.aliasOriginal == 5
assert user.readPrimitive() == float("-inf")
assert user.readPrimitive.__closure__ is None
assert user.readSurrogate() == "\ud800"
assert user.constTdz and user.earlyConst() == user.laterConst() == 17
user.earlyConst.__closure__[0].cell_contents = 29
assert user.earlyConst() == user.laterConst() == 29
for name in (
    "hidden", "bound", "loneSurrogate", "readLate", "late", "mirrored",
    "recurse", "patched", "live", "def", "delayed",
):
    assert name not in vars(user) and not hasattr(user, name), name
try:
    eval("hidden", user.read.__globals__)
except NameError:
    pass
else:
    raise AssertionError("private binding visible to eval")
views = dict(zip(user.read.__code__.co_freevars, user.read.__closure__))
views["hidden"].cell_contents = 19
assert user.read() == [19, 7, 2, 5]
user.update()
assert user.read() == [20, 8, 2, 5]
source.live = 11
source.default = 13
assert user.read() == [20, 11, 13, 5]
assert user.bumpAlias() == user.alias == 2

f = user.factorial
for _ in range(500):
    assert f(5) == 120
f.__closure__[0].cell_contents = lambda n: n + 10
assert f(5) == 70
f.__closure__[0].cell_contents = f
f.__code__ = user.alternate.__code__
assert f(2) == 25
# STDOUT: bindings ok
print("bindings ok")
