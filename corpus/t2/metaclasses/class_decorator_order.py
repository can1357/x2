# tier: 2
# features: metaclasses, metaclass
# expect: stdout
def deco(label):
    def apply(cls): print(label, cls.__name__); cls.labels += label; return cls
    return apply
@deco('outer')
@deco('inner')
class C: labels = ''
print(C.labels)
