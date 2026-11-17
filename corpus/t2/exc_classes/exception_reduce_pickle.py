# tier: 2
# features: exceptions, pickle
# expect: stdout
import pickle
class WithArgs(Exception):
    def __init__(self, a, b):
        super().__init__(a, b)
        self.a = a
class Custom(ValueError):
    pass
for error in [ValueError("v"), KeyError("k"), WithArgs(1, 2), Custom("c", 2), OSError(2, "nf", "p")]:
    clone = pickle.loads(pickle.dumps(error))
    print(type(clone).__name__, clone.args, str(clone), getattr(clone, "a", None))
e = Custom("x")
e.extra = "kept"
print(pickle.loads(pickle.dumps(e)).extra, e.__reduce__()[0].__name__)
