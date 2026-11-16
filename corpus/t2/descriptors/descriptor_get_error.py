# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __get__(self, obj, owner): raise AttributeError('absent')
class C:
    x = D()
    def __getattr__(self, name): return 'fallback:' + name
print(C().x)
