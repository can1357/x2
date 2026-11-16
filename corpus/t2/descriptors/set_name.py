# tier: 2
# features: descriptors, descriptor
# expect: stdout
class D:
    def __set_name__(self, owner, name): self.label = owner.__name__ + '.' + name
    def __get__(self, obj, owner): return self.label
class C: x = D()
print(C.x, C().x)
