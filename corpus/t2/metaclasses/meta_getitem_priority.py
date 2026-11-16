# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class M(type):
    def __getitem__(cls, key): return 'meta', key
class C(metaclass=M):
    def __class_getitem__(cls, key): return 'class', key
print(C[4])
