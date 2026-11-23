import abc
import sys
from collections.abc import Mapping

sys.path.insert(0, sys.argv[1])
import t_specmeta as m


class InitMeta(type):
    """A metaclass that keeps type's tp_new (no __new__)."""

    def __init__(cls, *args):
        super().__init__(*args)
        cls.tagged = True


class Tagged(metaclass=InitMeta):
    __slots__ = ()


def create(how, bases, *meta):
    try:
        cls = m.make(how, bases, *meta)
    except Exception as error:
        print(how, "!!", type(error).__name__, error)
        return None
    print(how, "->", cls.__name__, type(cls).__name__, [c.__name__ for c in cls.__mro__])
    return cls


# A single C base keeps plain `type` in every function.
for how in ("with_bases", "module_and_spec", "metaclass"):
    create(how, m.Base)

# A derived metaclass that keeps type's tp_new is used (its __init__ does not run).
for how in ("with_bases", "module_and_spec", "metaclass"):
    cls = create(how, (m.Base, Tagged))
    print("  tagged", cls.tagged, cls({"k": 1})["k"])

# A metaclass with its own tp_new, requested explicitly, is refused.
create("metaclass", (m.Base, Mapping), abc.ABCMeta)
create("metaclass", m.Base, abc.ABCMeta)
