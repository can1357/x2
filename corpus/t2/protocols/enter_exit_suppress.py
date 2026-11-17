# tier: 2
# features: dunders, with, contextmanager
# expect: stdout
class Ctx:
    def __init__(self, name, suppress):
        self.name = name
        self.suppress = suppress
    def __enter__(self):
        print("enter", self.name)
        return self.name.upper()
    def __exit__(self, kind, value, tb):
        print("exit", self.name, kind.__name__ if kind else None, value)
        return self.suppress

with Ctx("a", True) as v:
    print("body", v)
    raise ValueError("boom")
print("after a")
for suppress in [0, "", [], 1, "yes"]:
    try:
        with Ctx("b", suppress):
            raise KeyError("k")
        print("suppressed by", repr(suppress))
    except KeyError as error:
        print("propagated", repr(suppress), error)
with Ctx("c", False), Ctx("d", True):
    raise TypeError("inner")
print("done")
