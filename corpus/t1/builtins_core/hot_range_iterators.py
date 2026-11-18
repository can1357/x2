# tier: 1
# features: range, iter, jit
# expect: stdout
# Range iterators made in loops hot enough to trace: the range is fixed when the loop starts
# whatever the body does to its bound, big-int and descending ranges, reversed ranges, and
# explicit iterators that are exhausted once.
count = 0
for rep in range(300):
    n = rep % 7
    for i in range(n):
        n += 1
        count += i
print(count)

big = 2**70
acc = 0
for rep in range(200):
    for v in range(big, big + 3):
        acc += v - big
    for v in range(big + 3, big, -1):
        acc -= v - big
    for v in reversed(range(rep % 5)):
        acc += v
    for v in range(rep % 9, -3, -4):
        acc += v
print(acc)

it = iter(range(3))
for rep in range(100):
    for v in iter(range(rep % 4, 4)):
        acc += v
print(acc, list(it), list(it))
