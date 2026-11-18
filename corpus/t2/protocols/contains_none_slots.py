# tier: 2
# features: protocols, dunders, contains
# expect: stdout
class IterNone:
    __iter__ = None
class ContainsNone:
    __contains__ = None
class ContainsNoneIterable:
    __contains__ = None
    def __iter__(self):
        return iter([1])
class IterNoneSequence:
    __iter__ = None
    def __getitem__(self, index):
        if index < 3:
            return index
        raise IndexError
class BothNone:
    __iter__ = None
    __contains__ = None
class Sequence:
    def __getitem__(self, index):
        if index < 3:
            return index
        raise IndexError
class SequenceContainsNone(Sequence):
    __contains__ = None
class Plain:
    pass
class Restored(IterNone):
    def __iter__(self):
        return iter([7])
for cls in (IterNone, ContainsNone, ContainsNoneIterable, IterNoneSequence, BothNone,
            Sequence, SequenceContainsNone, Plain, Restored):
    for probe in (1, 7):
        try:
            print(cls.__name__, probe, probe in cls(), probe not in cls())
        except TypeError as e:
            print(cls.__name__, probe, 'TypeError:', e)
def loop(obj):
    out = []
    for i in range(300):
        try:
            out.append(i % 3 in obj)
        except TypeError as e:
            out.append(str(e))
    return out[-1], len(out)
print(loop(IterNone()))
print(loop(ContainsNone()))
print(loop(Sequence()))
for value in (5, None, 1.5):
    try:
        print(1 in value)
    except TypeError as e:
        print('TypeError:', e)
