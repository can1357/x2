# tier: 6
# features: load_name, store_name, exec
# expect: stdout
# Module- and class-scope name loads and stores in hot loops: locals, globals and builtins
# shadowing one another, non-str and str-subclass keys, custom mappings, deleted names.
import builtins

acc = 0
for i in range(3000):
    acc = acc + i
    total = len
    line = [i]
print(acc, total is len, line)
len = lambda x: -1
print(len('abc'))
del len; print(len('abc'))
globals()[7] = 'seven'
for i in range(2000):
    acc = acc - 1
print(acc, globals()[7])


class Key(str):
    __hash__ = str.__hash__

    def __eq__(self, other):
        print('eq', str(self), other)
        return str.__eq__(self, other)


namespace = {Key('zz'): 1, '__builtins__': builtins}
exec('for i in range(3): zz = i\nprint(zz)', namespace)
print(sorted(map(str, namespace)))


class Mapping(dict):
    def __getitem__(self, key):
        print('get', key)
        return dict.__getitem__(self, key)

    def __setitem__(self, key, value):
        print('set', key, value)
        dict.__setitem__(self, key, value)


exec('for i in range(2): x = i\nprint(x, abs(-3))', {'__builtins__': builtins}, Mapping())
exec('for i in range(2000): y = len\nprint(y("ab"), i)', {'__builtins__': {'len': lambda s: 99, 'range': range, 'print': print}})
exec('print(name)', {'__builtins__': builtins}, {'name': 'local'})
try:
    exec('for i in range(1000): q = i\nprint(missing)', {'__builtins__': builtins})
except NameError as error:
    print(type(error).__name__, error, error.name)


class Body:
    n = 0
    for k in range(1000):
        n = n + k
    alias = abs; print(n, alias(-2), acc)
print(Body.n, 'k' in vars(Body))
