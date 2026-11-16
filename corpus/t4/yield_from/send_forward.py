# tier: 4
# features: yield_from
# expect: stdout
def child():
    x = yield 'ready'
    yield x
def parent():
    yield from child()
x = parent()
print(next(x))
print(x.send('sent'))
x.close()
