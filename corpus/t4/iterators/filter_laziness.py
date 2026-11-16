# tier: 4
# features: iterators
# expect: stdout
def f(x):
    print('test', x)
    return x % 2
x = filter(f, [0, 1, 2, 3])
print('made')
print(next(x))
print(list(x), list(x))
