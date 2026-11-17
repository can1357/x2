# tier: 4
# features: generators, iterators
# expect: stdout
def counter():
    n = 0
    try:
        while True:
            received = yield n
            print("received", received)
            n += 1
    finally:
        print("counter closed at", n)

g = counter()
print(next(g), g.send("a"), g.send("b"))
print(list(zip(range(2), g)))
print(next(g))
for value in g:
    if value > 5:
        break
print("after break", value)
g.close()
print(next(g, "exhausted"))
