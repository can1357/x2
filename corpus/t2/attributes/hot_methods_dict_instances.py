# tier: 2
# features: quickening, instance_dict, shadowing
# expect: stdout
# Hot method calls on instances with a materialised __dict__; a later same-named instance
# attribute (through the dict or setattr) shadows the method at once.


class Point:
    def __init__(self, x):
        self.x = x

    def norm(self):
        return self.x * 2

    def tag(self):
        return "point"

class Sub(Point):
    def tag(self):
        return "sub"

def run(objects, rounds):
    total = 0
    tags = {}
    for _ in range(rounds):
        for o in objects:
            total += o.norm()
            t = o.tag()
            tags[t] = tags.get(t, 0) + 1
    return total, sorted(tags.items())

plain = [Point(i) for i in range(4)]
dicts = [Point(i) for i in range(4)]
for o in dicts:
    vars(o)  # materialise
    o.__dict__["extra"] = 1
subs = [Sub(i) for i in range(3)]
[o.__dict__ for o in subs]
print(run(plain, 300))
print(run(dicts, 300))
print(run(subs + dicts, 300))

# Shadow through the dict after the call site is hot.
victim = dicts[1]
victim.__dict__["norm"] = lambda: -1000
print(run(dicts, 50))
# Shadow through setattr, then remove the shadow again.
setattr(dicts[2], "tag", lambda: "own")
print(run(dicts, 50))
del dicts[2].tag
del victim.norm
print(run(dicts, 50))

# Many attributes: the dict has collisions and grows.
wide = Point(5)
for i in range(40):
    setattr(wide, f"a{i}", i)
print(run([wide] * 3, 200))
wide.__dict__["tag"] = lambda: "wide"
print(run([wide], 20))
