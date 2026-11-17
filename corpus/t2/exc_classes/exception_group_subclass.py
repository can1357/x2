# tier: 2
# features: exceptions, exception_groups, inheritance
# expect: stdout
class MyGroup(ExceptionGroup):
    def derive(self, excs):
        return MyGroup(self.message + "!", excs)

eg = MyGroup("base", [ValueError(1), TypeError(2)])
match, rest = eg.split(ValueError)
print(type(match).__name__, match.message, type(rest).__name__, rest.message)
try:
    raise eg
except* TypeError as group:
    print("caught", type(group).__name__, group.message)
except* ValueError as group:
    print("caught", type(group).__name__, group.message)
class Plain(ExceptionGroup):
    pass
m, r = Plain("p", [KeyError()]).split(KeyError)
print(type(m).__name__, r)
