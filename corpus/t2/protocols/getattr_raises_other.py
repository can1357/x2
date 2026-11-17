# tier: 2
# features: dunders, getattr, errors
# expect: stdout
class Strict:
    def __getattr__(self, name):
        if name == "boom":
            raise KeyError(name)
        if name == "attr":
            raise AttributeError("custom message")
        return 42

s = Strict()
print(s.anything, getattr(s, "x", 0))
print(hasattr(s, "attr"), getattr(s, "attr", "fallback"))
try:
    hasattr(s, "boom")
except KeyError as error:
    print("KeyError propagates:", error)
try:
    s.attr
except AttributeError as error:
    print("AttributeError:", error, error.name, error.obj is s)
