# tier: 2
# features: metaclasses, metaclass
# expect: stdout
class M(type):
    def __call__(cls, value):
        print('call', value); return super().__call__(value + 1)
class C(metaclass=M):
    def __init__(self, value): self.value = value
print(C(2).value)
