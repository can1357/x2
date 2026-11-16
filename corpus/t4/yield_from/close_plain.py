# tier: 4
# features: yield_from
# expect: stdout
def g():
    try: yield from range(3)
    finally: print('closed')
x = g()
print(next(x))
x.close()
print(next(x, 'done'))
