import sys

sys.path.insert(0, sys.argv[1])
import t_seqcheck as m


class Sub(m.Seq):
    pass


for obj in (m.Seq(), Sub()):
    print(type(obj).__name__, m.check(obj), end=" ")
    try:
        print(list(obj), list(iter(obj)), len(obj), obj[1])
    except Exception as e:
        print("!!", type(e).__name__, e)

mo = m.MapOnly()
print("MapOnly", m.check(mo), mo[2], len(mo), end=" ")
try:
    print(list(mo))
except TypeError as e:
    print("TypeError", e)


class MapSub(m.MapOnly):
    pass


class MapIndexed(m.MapOnly):
    def __getitem__(self, index):
        if index < 2:
            return index * 7
        raise IndexError(index)


def pack(*args):
    return args


for obj in (m.MapOnly(), MapSub(), MapIndexed(), m.SeqNoIter(), m.SeqNoIterSub(), m.MapSeq(), m.SpecSeq(), m.SpecSeqSub()):
    name = type(obj).__name__
    for label, run in [
        ("iter", lambda o: list(iter(o))),
        ("in", lambda o: 0 in o),
        ("reversed", lambda o: list(reversed(o))),
        ("unpack", lambda o: [*o]),
        ("call", lambda o: pack(*o)),
        ("tuple", tuple),
        ("check", m.check),
    ]:
        try:
            print(name, label, repr(run(obj)))
        except Exception as e:
            print(name, label, "!!", type(e).__name__, e)

# Cython's __Pyx_setup_reduce sets class attributes on spec types: the refreshed slots keep
# them sequences.
m.SpecSeq.__reduce_cython__ = lambda self: None
m.SpecSeqSub.__reduce_cython__ = lambda self: None
for obj in (m.SpecSeq(), m.SpecSeqSub()):
    print(type(obj).__name__, "after setattr", m.check(obj), list(obj))

try:
    first, *rest = m.MapOnly()
except TypeError as e:
    print("MapOnly star-assign", e)
