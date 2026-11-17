# tier: 6
# features: call, recursion
# expect: stdout
# A class whose __call__ is an instance of itself recurses through the call
# slot until RecursionError (test_descr.test_recursive_call).
class A:
    pass

A.__call__ = A()
try:
    A()()
except RecursionError:
    print("RecursionError")


class B:
    def __call__(self, n):
        return n


B.__call__ = B()
try:
    B()(1)
except RecursionError:
    print("RecursionError again")
print("still alive", (lambda: 3)())
