# tier: 4
# features: yield_from
# expect: stdout
class I:
    def __iter__(self): return self
    def __next__(self): return 1
    def close(self): raise LookupError('close')
def g():
    try: yield from I()
    finally: print('parent finally')
x = g()
print(next(x))
try: x.close()
except Exception as e: print(type(e).__name__)
