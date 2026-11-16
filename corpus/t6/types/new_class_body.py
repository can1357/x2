# tier: 6
# features: types
# expect: stdout
from types import new_class
class Base:
    def f(self): return self.value
log = []
def body(ns):
    log.append('body')
    ns['value'] = 9
C = new_class('C', (Base,), {}, body)
print(C.__name__, C().f(), issubclass(C, Base), log)
