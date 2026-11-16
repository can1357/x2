# tier: 4
# features: yield_from
# expect: stdout
def child():
    yield 1
    return 42
def parent():
    value = yield from child()
    yield value
print(list(parent()))
