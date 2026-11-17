# tier: 2
# features: dunders, call, callable
# expect: stdout
class Adder:
    def __init__(self, n):
        self.n = n
    def __call__(self, x, *, scale=1):
        return (x + self.n) * scale

add = Adder(3)
print(add(1), add(1, scale=10), callable(add), callable(Adder))
print(list(map(add, [1, 2])))
try:
    add()
except TypeError as error:
    print("TypeError:", error)
class NotCallable:
    pass
try:
    NotCallable()()
except TypeError as error:
    print("TypeError:", error)
class InstanceCall:
    pass
obj = InstanceCall()
obj.__call__ = lambda: "instance attr"
try:
    obj()
except TypeError as error:
    print("TypeError:", error)
