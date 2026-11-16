# tier: 4
# features: yield_from
# expect: stdout
def child():
    try: yield 'child'
    finally: print('child closed')
def parent():
    try: yield from child()
    finally: print('parent closed')
x = parent()
print(next(x))
x.close()
