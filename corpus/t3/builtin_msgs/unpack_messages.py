# tier: 3
# features: exceptions, unpacking, messages
# expect: stdout
cases = [lambda: [a, b] == (lambda: (1, 2, 3))(), ]
def unpack(value, n):
    if n == 2:
        a, b = value
    elif n == 3:
        a, b, c = value
    else:
        a, *b = value
    return "ok"
for value, n in [((1,), 2), ((1, 2, 3), 2), ((1, 2), 3), (5, 2), ((), 1), ("ab", 2), (iter([1, 2, 3, 4]), 3)]:
    try:
        print(unpack(value, n))
    except (ValueError, TypeError) as error:
        print(type(error).__name__ + ":", error)
try:
    [x] = {}
except ValueError as error:
    print("ValueError:", error)
