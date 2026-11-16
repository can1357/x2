# tier: 2
# features: descriptors, descriptor
# expect: stdout
class C:
    @staticmethod
    def f(x): return x + 1
print(C.f(2), C().f(3), C.__dict__['f'](4))
