# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): return self
    def __exit__(self, typ, value, tb):
        print(typ is ValueError, value is original, tb is value.__traceback__)
        return True
original = ValueError('x')
with Manager(): raise original
print('suppressed')
