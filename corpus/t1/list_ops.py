# tier: 1
# features: list, slicing, sort
# expect: stdout
xs = [5, 3, 8, 1]
xs.append(9)
xs.insert(0, 7)
xs.insert(-1, 2)
xs.insert(100, 4)
print(xs, len(xs))
print(xs.pop(), xs.pop(0), xs.pop(-2), xs)
xs[1:3] = [10, 20, 30]
print(xs)
xs[::2] = [0] * len(xs[::2])
print(xs)
del xs[1::3]
print(xs)
ys = sorted(["banana", "Apple", "cherry", "apple"], key=str.lower)
print(ys, sorted(ys, reverse=True))
pairs = [(2, "b"), (1, "z"), (2, "a"), (1, "a")]
pairs.sort(key=lambda p: p[0])
print(pairs)
zs = [1, 2, 3]
zs.extend(zs)
zs += [4]
print(zs, zs.index(3), zs.count(1), zs * 2 == zs + zs)
zs.reverse()
zs.remove(1)
print(zs, [] == [], [1, 2] < [1, 3], [1, 2] < [1, 2, 0])
nested = [[0] * 2] * 2
nested[0][0] = 1
print(nested)
try:
    [].pop()
except IndexError as e:
    print("IndexError:", e)
