# tier: 4
# features: iterators
# expect: stdout
def f(x):
    print('call', x)
    return x * 2
x = map(f, [1, 2])
print('made')
print(next(x))
print(list(x), list(x))
