# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class M(type):
    @classmethod
    def __prepare__(meta, name, bases): print('prepare', name); return {'seed': 7}
    def __new__(meta, name, bases, ns):
        print('new', ns['answer']); return super().__new__(meta, name, bases, ns)
class C(metaclass=M): answer = seed + 1
print(C.seed, C.answer)
