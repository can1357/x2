# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    x = 1
    def __getattribute__(self, name): raise AttributeError(name)
    def __getattr__(self, name): return 'fallback:' + name
print(C().x)
