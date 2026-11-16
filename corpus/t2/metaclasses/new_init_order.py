# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class M(type):
    def __new__(meta, name, bases, ns):
        print('new', name); ns['x'] = 4
        return super().__new__(meta, name, bases, ns)
    def __init__(cls, name, bases, ns):
        print('init', name, cls.x); super().__init__(name, bases, ns)
class C(metaclass=M): pass
print(C().x)
