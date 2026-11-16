# tier: 4
# features: yield_from
# expect: stdout
def child():
    try: yield 1
    except ValueError: return 88
def parent():
    yield (yield from child())
x = parent()
print(next(x))
print(x.throw(ValueError()))
x.close()
