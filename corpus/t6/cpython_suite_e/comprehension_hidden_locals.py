# tier: 6
# features: comprehensions, frames, locals, cpython_suite
# expect: stdout
# PEP 709: while an inlined comprehension runs in a module or class body, frame.f_locals is
# a FrameLocalsProxy over the comprehension's variables and locals() a dict of them; outside
# it the namespace is back (test_listcomps test_frame_locals, test_iter_var_available).
import sys

y = 5
print([locals() for x in [1]])
print([list(locals()) for x in [1]])
print([dict(sys._getframe().f_locals) for q in [2]])
print(type([sys._getframe().f_locals for a in [0]][0]).__name__)
print(type(sys._getframe().f_locals).__name__, "y" in locals())


class C:
    z = 1
    seen = [sorted(locals()) for k in [3]]
    proxy = [type(sys._getframe().f_locals).__name__ for k in [4]]
    after = "z" in locals()


print(C.seen, C.proxy, C.after)


def function():
    w = 2
    return [sorted(locals()) for v in [5]]


print(function())
