# tier: 2
# features: basics
# expect: stdout
class C:
    def f(self):
        self = 19
        return self
c = C()
print(c.f(), type(c).__name__)
