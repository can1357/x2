# tier: 4
# features: generators, yield_from, iterators
# expect: stdout
def delegate(source):
    result = yield from source
    print("delegate result", result)

print(list(delegate([1, 2])))
print(list(delegate("ab")))
print(list(delegate(range(3, 0, -1))))
print(list(delegate({"k": 1}.items())))
print(list(delegate(iter((7,)))))
print(list(delegate(map(str, [1, 2]))))
g = delegate([1])
next(g)
try:
    g.send(None)
except StopIteration:
    print("send None to list iterator: done")
g = delegate(iter([1, 2]))
next(g)
try:
    g.send("x")
except AttributeError as error:
    print("AttributeError:", error)
