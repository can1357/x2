# tier: 3
# features: with
# expect: stdout
class Truth:
    def __bool__(self): raise ValueError('wrong bool')
class Manager:
    def __enter__(self): pass
    def __exit__(self, *args): return Truth()
with Manager(): print('body')
print('after')
