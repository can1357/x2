# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class C:
    def __class_getitem__(cls, key): return cls.__name__, key
class D(C): pass
print(C[1], D[1, 2], C[:3][1].stop)
