# tier: 4
# features: yield_from
# expect: stdout
def g():
    try: yield from [1, 2]
    except ValueError: yield 'parent caught'
x = g()
print(next(x))
print(x.throw(ValueError('x')))
print(next(x, 'done'))
