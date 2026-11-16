# tier: 2
# features: builtin_subclasses
# expect: stdout
class C(list):
    def append(self, value): self.extend([value, value])
c = C([1, 2])
print(c.append(4))
print(c if isinstance(c, (list, dict, tuple)) else str(c))
