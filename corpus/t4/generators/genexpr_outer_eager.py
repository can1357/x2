# tier: 4
# features: generators, genexpr
# expect: stdout
def source():
    print('source')
    return [1, 2]
x = (print('item', n) for n in source())
print('made')
print(list(x))
