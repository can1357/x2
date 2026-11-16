# tier: 2
# features: descriptors, descriptor
# expect: stdout
class C:
    @classmethod
    def f(cls): return 'class'
c = C(); c.f = lambda: 'instance'
print(c.f(), C.f())
