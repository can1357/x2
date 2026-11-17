# tier: 4
# features: generators, builtins, join, dict
# expect: stdout
def words():
    yield "a"
    yield "b"
    yield 3

try:
    "-".join(words())
except TypeError as error:
    print("TypeError:", error)
print("-".join(w for w in ["x", "y"]))
def pairs():
    yield ("k", 1)
    yield ["j", 2]
    yield "ab"
    yield (1, 2, 3)
try:
    dict(pairs())
except ValueError as error:
    print("ValueError:", error)
print(dict(p for p in [("a", 1), "bc"]))
print(sorted(dict.fromkeys(x % 3 for x in range(10))))
