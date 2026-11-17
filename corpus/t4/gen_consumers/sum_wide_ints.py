# tier: 4
# features: generators, builtins, sum, int
# expect: stdout
def squares(n):
    for i in range(n):
        yield i * i

def items(*values):
    yield from values

class MyInt(int):
    def __add__(self, other):
        return "MyInt.__add__"
    __radd__ = __add__

big = 2**46
print(sum(squares(3000)), sum(squares(300000)))
print(sum(items(big - 1, 1, True, False, -big)), sum([big - 1, 1, True]))
print(sum(items(2**62, 2**62, 2**62, -5)), sum(items(2**63 - 1, 1)))
print(sum(items(2**126, 2**126, 2**126)), sum(items(-2**127, -1, 2**127)))
print(sum(items(big, big), big), sum(items(1, 2), 2**80), sum(items(), big * 4))
print(sum(items(big * 2, 0.5)), sum(items(big * 4, 1, 2.5, 3)))
print(sum(items(big * 4, MyInt(1))))
try:
    sum(items(big * 4, MyInt(1), 5))
except TypeError as error:
    print("TypeError:", error)
print(sum(items(big * 4, 2 + 1j)), sum(items(big * 4, True), True))
for bad in (items(big * 4, "x"), items(big * 4, None)):
    try:
        sum(bad)
    except TypeError as error:
        print("TypeError:", error)
total = sum(i for i in range(10**6))
print(total, type(total).__name__)
print(sum(items(True, True, True)), sum((), True))

# A hot YIELD overflows in either direction. It must be retried exactly once by
# the i128 path, including when the intervening bool offer switched modes.
def paired(steps, second):
    for step in steps:
        yield step
        yield second

limit = 2**63 - 1
print(sum(paired([1] * 600, True), limit - 195))
print(sum(paired([-3] * 600, False), -limit + 195))
# The same YIELD returns to signed-64 mode after a temporary overflow.
print(sum(paired([3] * 601 + [-5] * 600, False), limit - 195))
