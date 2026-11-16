# tier: 4
# features: generators, lazy
# expect: stdout
def g():
    print('started')
    yield 3
x = g()
print('created')
print(next(x))
x.close()
