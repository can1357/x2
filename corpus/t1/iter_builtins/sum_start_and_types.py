# tier: 1
# features: builtins, sum
# expect: stdout
print(sum([]), sum([], 10), sum([1.5, 2]), sum([[1], [2]], []), sum(((1,), (2,)), ()))
print(sum([0.1] * 10), sum(range(101)), sum([True, True, False]), sum([1, 2], start=-3))
print(sum([2**62, 2**62, 2**62]), sum([1e308, 1e308]), sum([1j, 2]))
for bad in [lambda: sum(["a", "b"], ""), lambda: sum([b"a"], b""), lambda: sum([bytearray(b"a")], bytearray()), lambda: sum(5)]:
    try:
        bad()
    except TypeError as error:
        print("TypeError:", error)
