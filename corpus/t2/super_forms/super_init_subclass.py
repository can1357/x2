# tier: 2
# features: super, init_subclass
# expect: stdout
class Plugin:
    registry = []
    def __init_subclass__(cls, key=None, **kwargs):
        super().__init_subclass__(**kwargs)
        Plugin.registry.append((cls.__name__, key))

class A(Plugin, key="a"):
    pass

class B(A):
    def __init_subclass__(cls, **kwargs):
        print("B hook", cls.__name__)
        super().__init_subclass__(key="from-b", **kwargs)

class C(B):
    pass

print(Plugin.registry)
try:
    class D(Plugin, bogus=1):
        pass
except TypeError as error:
    print("TypeError:", error)
