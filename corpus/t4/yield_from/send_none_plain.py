# tier: 4
# features: yield_from
# expect: stdout
def g():
    yield from (1, 2)
x = g()
print(next(x), x.send(None), next(x, 'done'))
