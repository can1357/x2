# tier: 3
# features: with
# expect: stdout
class Truth:
    def __bool__(self):
        print('bool')
        return True
class Manager:
    def __enter__(self): pass
    def __exit__(self, *args): return Truth()
with Manager(): raise ValueError
print('after')
