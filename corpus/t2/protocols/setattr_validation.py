# tier: 2
# features: dunders, setattr
# expect: stdout
class Typed:
    fields = {"x": int, "name": str}
    def __setattr__(self, name, value):
        expected = self.fields.get(name)
        if expected is None:
            raise AttributeError(f"no field {name!r}")
        if not isinstance(value, expected):
            raise TypeError(f"{name} must be {expected.__name__}, not {type(value).__name__}")
        super().__setattr__(name, value)

t = Typed()
t.x = 5
t.name = "n"
print(t.x, t.name, sorted(vars(t)))
for name, value in [("x", "5"), ("y", 1), ("name", 3)]:
    try:
        setattr(t, name, value)
    except (TypeError, AttributeError) as error:
        print(type(error).__name__ + ":", error)
object.__setattr__(t, "y", "bypass")
print(t.y)
