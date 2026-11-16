# tier: 4
# features: yield_from
# expect: stdout
def g():
    result = yield from [1, 'é', 2**80]
    print('return', result)
print(list(g()))
