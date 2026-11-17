# tier: 1
# features: py315, frozendict, builtins
# expect: stdout
# Builtins treat frozendict as an immutable mapping.
fd = frozendict(a=1, b=2)
print(isinstance(fd, dict), issubclass(frozendict, dict), type(fd).__name__)
print(frozendict.__mro__, frozendict.__module__)
print(type(fd) is frozendict, frozendict.__base__)
import collections.abc as abc
print(isinstance(fd, abc.Mapping), isinstance(fd, abc.MutableMapping))
print(isinstance(fd, abc.Hashable), isinstance(fd, abc.Collection))
print(issubclass(frozendict, abc.Reversible), isinstance(fd.keys(), abc.KeysView))
print(sorted(fd), list(map(str.upper, fd)), list(filter(lambda k: k > "a", fd)))
print(any(fd), all(frozendict({0: 0})), len(frozendict(fd, c=3)))
print(str(fd).startswith("frozendict("), format(fd), format(fd, ""))
print(vars(type(fd)) is not None, "__hash__" in vars(frozendict), "__hash__" in vars(dict))
print(frozendict.__hash__ is not None, dict.__hash__)
print(callable(frozendict), frozendict.__name__, frozendict.__qualname__)
try:
    format(fd, "x")
except TypeError as exc:
    print("TypeError", exc)
