# tier: 1
# features: builtins, map, filter, reversed
# expect: stdout
print(list(map(pow, [2, 3], [3, 2], [5, 5])))
print(list(filter(None, [0, 1, "", "a", None, [], [0]])))
print(list(filter(lambda x: x % 2, range(7))))
print(list(reversed("abc")), list(reversed(range(1, 7, 2))), list(reversed([])))
m = map(str.upper, "ab")
print(next(m), list(m), list(m))
try:
    list(map(len, [1]))
except TypeError as error:
    print("TypeError:", error)
try:
    reversed({1: 2}.items()).__next__()
    print("dict items reversible")
except TypeError as error:
    print("TypeError:", error)
try:
    map()
except TypeError as error:
    print("TypeError:", error)
