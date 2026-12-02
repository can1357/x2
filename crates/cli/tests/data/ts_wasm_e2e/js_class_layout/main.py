# RUN: --jit=off --baseline=off %s

import classes

assert classes.Base.__static_attributes__ == ("base",)
assert classes.Child.__static_attributes__ == (
    "arrow", "direct", "field", "known", "parameter"
)
c = classes.Child(11, "dynamic")
assert (c.base, c.field, c.known, c.parameter, c.direct, c.dynamic) == (1, 2, 3, 11, 6, 7)
assert c.getPrivate() == 4 and not hasattr(c, "#privateField")
c.method()
assert c.arrow == 8 and c.field == 3
# The five public derived names use slots, the private field a hidden slot, and a class with
# private fields keeps its trailing __dict__ word.
assert c.__sizeof__() - classes.Base().__sizeof__() == 7 * 8
# STDOUT: layout ok
print("layout ok")
