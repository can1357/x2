# tier: 4
# features: generators, yield_from, throw, close
# expect: stdout
def inner():
    try:
        yield 1
        yield 2
    except ValueError as error:
        print("inner caught", error)
        yield "recovered"
    finally:
        print("inner finally")

def outer():
    yield from inner()
    yield "outer tail"

g = outer()
print(next(g), g.throw(ValueError("x")), next(g), next(g, "end"))
g = outer()
next(g)
g.close()
print("closed")
g = outer()
next(g)
try:
    g.throw(KeyError("k"))
except KeyError as error:
    print("KeyError propagated", error)
def over_list():
    yield from [1, 2]
g = over_list()
next(g)
try:
    g.throw(TypeError("into list"))
except TypeError as error:
    print("TypeError:", error)
