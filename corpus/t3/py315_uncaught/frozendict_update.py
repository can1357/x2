# tier: 3
# features: py315, frozendict, uncaught
# expect: error: AttributeError
# frozendict has no update method.
settings = frozendict(a=1)
print(hasattr(settings, "update"))
settings.update(b=2)
