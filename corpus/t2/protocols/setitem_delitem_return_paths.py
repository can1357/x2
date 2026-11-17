# tier: 2
# features: dunders, setitem, delitem
# expect: stdout
class Store:
    def __init__(self):
        self.data = {}
    def __setitem__(self, key, value):
        if key == "bad":
            raise KeyError("refused")
        self.data[key] = value
        return "ignored return"
    def __delitem__(self, key):
        del self.data[key]

s = Store()
s["a"] = 1
s["b"], s["c"] = 2, 3
print(sorted(s.data.items()), hasattr(s, "__getitem__"))
try:
    s["a"] += 1
except TypeError as error:
    print("TypeError:", error)
try:
    s["bad"] = 0
except KeyError as error:
    print("KeyError:", error)
del s["b"]
try:
    del s["b"]
except KeyError as error:
    print("KeyError:", error)
print(sorted(s.data))
