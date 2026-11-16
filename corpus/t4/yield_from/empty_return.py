# tier: 4
# features: yield_from
# expect: stdout
def child():
    if False: yield
    return 'empty'
def parent():
    yield (yield from child())
print(list(parent()))
