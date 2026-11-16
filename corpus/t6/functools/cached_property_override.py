# tier: 6
# features: functools
# expect: stdout
from functools import cached_property
class C:
    calls = 0
    @cached_property
    def value(self):
        self.calls += 1
        return self.calls
c = C()
print(c.value, c.value, c.calls)
c.value = 9
print(c.value)
del c.value
print(c.value, c.calls)
