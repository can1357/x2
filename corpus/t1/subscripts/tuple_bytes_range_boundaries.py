# tier: 1
# features: tuples, bytes, range, indexing
# expect: stdout
t, b, r = (1, 2), b"ab", range(5, 10, 2)
for container in [t, b, r]:
    for i in [-1, 0, 2, -3]:
        try:
            print(type(container).__name__, i, container[i])
        except IndexError as error:
            print(type(container).__name__, i, "IndexError:", error)
try:
    t[0] = 1
except TypeError as error:
    print("TypeError:", error)
try:
    b[0] = 1
except TypeError as error:
    print("TypeError:", error)
print(r[-1], r[1:], r[::-1], range(2**70)[2**69])
try:
    len(range(2**70))
except OverflowError as error:
    print("OverflowError:", error)
try:
    range(0)[0]
except IndexError as error:
    print("IndexError:", error)
