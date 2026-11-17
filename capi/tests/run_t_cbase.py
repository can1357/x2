import sys

sys.path.insert(0, sys.argv[1])
import t_cbase as m

C = m.Concrete
print("base", C.__base__.__name__)
print("bases", [b.__name__ for b in C.__bases__])
print("mro", [b.__name__ for b in C.__mro__])
print("abstract base", m.Abstract.__base__.__name__)


class Sub(C):
    pass


print("sub base", Sub.__base__.__name__)
print("issubclass", issubclass(C, float), issubclass(C, m.Abstract))
