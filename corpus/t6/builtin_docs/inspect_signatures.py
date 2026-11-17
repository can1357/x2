# tier: 6
# features: builtins, introspection, inspect
# expect: stdout
# inspect.signature of builtin functions, methods, class methods, static methods, slot
# wrappers, method-wrappers, bound builtin methods and types.
import inspect

samples = [
    len, divmod, abs, isinstance, getattr, iter, next, max, print, sorted, round, pow,
    list.append, list.sort, list.index, dict.get, dict.pop, dict.fromkeys, dict.update,
    str.replace, str.split, str.join, str.format, str.maketrans, bytes.fromhex,
    bytes.decode, bytearray.extend, int.to_bytes, int.from_bytes, int.bit_length,
    float.fromhex, float.as_integer_ratio, complex.conjugate, tuple.count, set.add,
    frozenset.union, range.index, memoryview.tobytes, object.__init__, object.__eq__,
    object.__reduce_ex__, object.__init_subclass__, type.mro, int.__add__, int.__new__,
    str.__getitem__, list.__getitem__, dict.__contains__, [].append, (1).__add__,
    "x".startswith, {}.setdefault, int, float, complex, bool, range, slice, property,
    staticmethod, classmethod, enumerate, zip, map, filter, reversed, memoryview,
]
for sample in samples:
    label = getattr(sample, "__qualname__", None) or repr(sample)
    try:
        print(label, inspect.signature(sample))
    except (TypeError, ValueError) as error:
        print(label, type(error).__name__)
