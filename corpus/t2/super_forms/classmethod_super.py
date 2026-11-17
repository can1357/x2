# tier: 2
# features: super, classmethod
# expect: stdout
class Registry:
    names = []
    @classmethod
    def register(cls, name):
        cls.names = cls.names + [f"{cls.__name__}:{name}"]
        return cls

class Plugins(Registry):
    names = []
    @classmethod
    def register(cls, name):
        print("Plugins.register", cls.__name__, name)
        return super().register(name.upper())

class Extra(Plugins):
    names = []

print(Plugins.register("a").__name__)
print(Extra.register("b").__name__)
print(Registry.names, Plugins.names, Extra.names)
