# tier: 6
# features: marshal, code, match, classes, type_params
# expect: stdout
from _codecheck import roundtrip, run, same
SOURCE = '''
class Point:
    """A point."""
    __match_args__ = ('x', 'y')
    def __init__(self, x, y):
        self.x, self.y = x, y
    @property
    def norm(self):
        return abs(self.x) + abs(self.y)
    def __repr__(self):
        return f'Point({self.x!r}, {self.y:>3})'
class Child(Point):
    def __init__(self, x):
        super().__init__(x, -x)
def where(p):
    match p:
        case Point(0, y=yy):
            return f'axis {yy!r:>3}'
        case Point(x, y) if x == y:
            return 'diagonal'
        case [first, *rest]:
            return ('seq', first, rest)
        case {'k': value, **others}:
            return ('map', value, others)
        case 1 | 2 | 'three':
            return 'literal'
    return 'other'
def guarded(n):
    try:
        raise KeyError(n)
    except* KeyError as group:
        n = len(group.exceptions)
    finally:
        n += 1
    return n
type Alias[T] = list[T]
def generic[T: int, *Ts, **P](value: T) -> T:
    return value
class Box[V]:
    item: V
RESULTS = (where(Point(0, 9)), where(Point(2, 2)), where([1, 2, 3]), where({'k': 8, 'z': 0}),
           where(2), where(Child(3)), Child(5).norm, repr(Point(1, 2)), guarded(1),
           Alias.__value__, generic(5), [t.__name__ for t in generic.__type_params__],
           Box.__type_params__[0].__name__, Box.__annotations__ if False else Point.__doc__)
'''
original = compile(SOURCE, 'classes.py', 'exec')
loaded = roundtrip(original)
print(same(original, loaded))
first, second = run(original)['RESULTS'], run(loaded)['RESULTS']
print(repr(first) == repr(second))
for item in second:
    print(item)
print(type(run(loaded)['Child'](1)).__mro__[1].__qualname__)
