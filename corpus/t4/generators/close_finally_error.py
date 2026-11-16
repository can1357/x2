# tier: 4
# features: generators, close
# expect: stdout
def g():
    try: yield 1
    finally: raise LookupError('cleanup')
x = g()
next(x)
try: x.close()
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))
