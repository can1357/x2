# tier: 6
# features: builtin_functions, builtins, descriptors, print
# expect: stdout
class A:
    value = 3
    @classmethod
    def cls(cls):
        return cls.value
    @staticmethod
    def stat(x):
        return x + 1
    @property
    def prop(self):
        return self.value * 2
class B(A):
    value = 5
print(A.cls(), B().cls(), B.stat(2), B().prop)
