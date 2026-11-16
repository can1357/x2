# tier: 4
# features: generators, send
# expect: stdout
def g():
    x = yield 'ready'
    yield x * 2
x = g()
print(next(x))
print(x.send(2**46))
x.close()
