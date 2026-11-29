# RUN: --jit=off --baseline=off %s
# RUN: --jit=off --baseline=always %s
# RUN: --jit=on --jit-hotloop=4 %s
# RUN: --jit=off --baseline=off --gc-verify %s
# STDOUT: ../ok.out
import math
try:
    math.sqrt.foo = 1
except AttributeError as error:
    assert "no __dict__" in str(error) or "has no attribute" in str(error), error
else:
    raise AssertionError("setting an attribute of a builtin must raise")
assert math.sqrt.__name__ == "sqrt"
assert not hasattr(math.sqrt, "name")
assert not hasattr(len, "__dict__")
print("ok")
