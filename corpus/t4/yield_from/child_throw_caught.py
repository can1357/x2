# tier: 4
# features: yield_from
# expect: stdout
def child():
    try: yield 1
    except KeyError: yield 'caught'
    return 9
def parent():
    yield (yield from child())
x = parent()
print(next(x))
print(x.throw(KeyError('x')))
print(next(x))
x.close()
