# tier: 4
# features: iterators
# expect: stdout
n = 0
def f():
    global n
    n += 1
    if n == 1: raise ValueError
    return 0
x = iter(f, 0)
try: next(x)
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))
