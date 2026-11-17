# tier: 2
# features: super, closures, comprehensions
# expect: stdout
class A:
    def items(self):
        return [1, 2, 3]

class B(A):
    def items(self):
        def inner():
            return super(B, self).items()
        return [x * 10 for x in super().items()] + inner()

    def lazy(self):
        return [super().items() for _ in range(2)]

    def gen(self):
        return list(x for x in super().items())

print(B().items())
print(B().lazy())
print(B().gen())
