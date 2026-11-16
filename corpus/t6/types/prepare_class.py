# tier: 6
# features: types
# expect: stdout
from types import prepare_class
class Meta(type):
    @classmethod
    def __prepare__(cls, name, bases, **kw): return {'seed': name}
meta, ns, kw = prepare_class('Example', (), {'metaclass': Meta, 'extra': 4})
print(meta is Meta, ns, kw)
