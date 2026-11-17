# tier: 1
# features: slicing, lists, strings
# expect: stdout
data = list(range(10))
s = "abcdefghij"
for start, stop, step in [(None, None, -1), (8, 2, -2), (-3, None, None), (None, -3, 3),
                          (100, None, -4), (-100, 100, 7), (5, 5, 1), (2, 8, -1), (None, None, 11)]:
    sl = slice(start, stop, step)
    print((start, stop, step), data[sl], s[sl], tuple(data)[sl] == tuple(data[sl]), sl.indices(10))
try:
    data[::0]
except ValueError as error:
    print("ValueError:", error)
print(data[2**80:], s[-2**80:3], range(10)[::-3])
