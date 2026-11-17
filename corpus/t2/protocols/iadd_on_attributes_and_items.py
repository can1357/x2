# tier: 2
# features: dunders, inplace, attributes
# expect: stdout
class Log:
    def __init__(self):
        self.ops = []
    def __getattr__(self, name):
        self.ops.append(("get", name))
        return 0
    def __setattr__(self, name, value):
        if name == "ops":
            object.__setattr__(self, name, value)
        else:
            self.ops.append(("set", name, value))

log = Log()
log.count += 5
print(log.ops)
class Items:
    def __init__(self):
        self.ops = []
    def __getitem__(self, key):
        self.ops.append(("getitem", key))
        return [1]
    def __setitem__(self, key, value):
        self.ops.append(("setitem", key, value))
items = Items()
items["k"] += [2]
print(items.ops)
