# tier: 2
# features: basics
# expect: stdout
class Outer:
    class Inner: pass
print(Outer.__name__, Outer.Inner.__qualname__, Outer.__module__)
