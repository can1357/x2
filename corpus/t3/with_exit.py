# tier: 3
# features: with, context-managers, exceptions
# expect: stdout
class Manager:
    def __init__(self, name, suppress=False):
        self.name = name
        self.suppress = suppress

    def __enter__(self):
        print("enter", self.name)
        return self.name.upper()

    def __exit__(self, kind, value, tb):
        print("exit", self.name, kind.__name__ if kind else None, value)
        return self.suppress


with Manager("a") as got:
    print("body", got)
with Manager("b", suppress=True):
    raise RuntimeError("swallowed")
print("after b")
try:
    with Manager("c"):
        1 / 0
except ZeroDivisionError as e:
    print("propagated:", e)
with Manager("outer") as o, Manager("inner", suppress=True) as i:
    print("both", o, i)
    raise ValueError("inner handles it")
print("after nested")


def returns_inside():
    with Manager("r"):
        return "value"


print(returns_inside())
try:
    with object():
        pass
except TypeError as e:
    print("TypeError:", e)
