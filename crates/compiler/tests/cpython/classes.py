def simple_class():
    class C:
        pass
    return C


def class_with_methods(base, meta):
    class Point(base, metaclass=meta):
        """A point."""
        dims = 2

        def __init__(self, x, y):
            self.x = x
            self.y = y
            self.__private = 0

        def norm(self):
            return (self.x ** 2 + self.y ** 2) ** 0.5

        @property
        def first(self):
            return self.x

        def uses_super(self):
            return super().norm()

        @classmethod
        def make(cls, *args):
            return cls(*args)
    return Point


def class_closure(k):
    class Template:
        key = k
        values = [k * i for i in range(3)]

        def generic(self, args, kws):
            return k, args, kws

        def __class_getitem__(cls, item):
            return __class__
    return Template


def class_annotations(flag):
    class Record:
        name: str
        count: int = 0
        if flag:
            extra: float = 1.0
    return Record


def decorated_class(decorator, *bases, **kwargs):
    @decorator
    class Wrapped(*bases, **kwargs):
        def method(self):
            return self.attr
    return Wrapped


def nested_classes():
    class Outer:
        class Inner:
            def get(self):
                return 1
        def make(self):
            return self.Inner()
    return Outer
