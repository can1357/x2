# tier: 4
# features: generators, builtins, join, str, bytes
# expect: stdout
def items(*values):
    for value in values:
        yield value

print(",".join(str(i) for i in range(5)), repr("".join(x for x in [])))
print("-".join(items("a", "b", "c")), "|".join(items("solo")))
for bad in (items("a", "b", 3), items(None), items("a", b"x")):
    try:
        "-".join(bad)
    except TypeError as error:
        print("TypeError:", error)
    print(bad.gi_frame is None, next(bad, "end"))

def raising():
    yield "a"
    yield "b"
    raise KeyError("mid")

gen = raising()
try:
    ",".join(gen)
except KeyError as error:
    print("KeyError:", error, gen.gi_running, gen.gi_frame is None)

def selfish():
    yield "x"
    yield ",".join(holder[0])

holder = [selfish()]
try:
    print(",".join(holder[0]))
except ValueError as error:
    print("ValueError:", error)

class Sub(str):
    pass

print(repr(":".join(items(Sub("p"), "q"))), type(":".join(items(Sub("p")))).__name__)
partial = items("1", "2", "3", "4")
next(partial)
print("+".join(partial), next(partial, "done"))

def nested(depth):
    if depth == 0:
        return "leaf"
    return "[" + ",".join(nested(depth - 1) for _ in range(2)) + "]"

print(nested(3))
print(b"/".join(items(b"a", bytearray(b"b"), memoryview(b"c"))))
try:
    b"/".join(items(b"a", "s"))
except TypeError as error:
    print("TypeError:", error)
