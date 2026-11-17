import datetime as dt
import gc
import sys
import weakref

sys.path.insert(0, sys.argv[1])
import t_tzinfo as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


Fixed = m.Fixed
show("type", lambda: (Fixed.__name__, Fixed.__module__, Fixed.__base__ is dt.tzinfo))
show("mro", lambda: [k.__name__ for k in Fixed.__mro__])
show("subclass", lambda: (issubclass(Fixed, dt.tzinfo), issubclass(m.Static, dt.tzinfo)))

cet = Fixed(60, "CET")
show("instance", lambda: (isinstance(cet, dt.tzinfo), type(cet).__name__, cet.state()))
show("probe", lambda: m.probe(cet))
moment = dt.datetime(2024, 7, 1, 12, 30, tzinfo=cet)
show("aware", lambda: (str(moment), moment.utcoffset(), moment.tzname(), moment.dst()))
show("calls", lambda: (cet.calls, cet.state()[2]))
show("probe datetime", lambda: m.probe(moment))
show("astimezone utc", lambda: str(moment.astimezone(dt.timezone.utc)))
show("astimezone fixed", lambda: str(dt.datetime(2024, 1, 1, tzinfo=dt.timezone.utc).astimezone(cet)))
show("compare", lambda: moment == dt.datetime(2024, 7, 1, 11, 30, tzinfo=dt.timezone.utc))
show("hash", lambda: hash(moment) == hash(dt.datetime(2024, 7, 1, 11, 30, tzinfo=dt.timezone.utc)))
show("time", lambda: (str(dt.time(5, tzinfo=cet)), dt.time(5, tzinfo=cet).utcoffset()))
show("bad arg", lambda: cet.utcoffset(3))
show("calls readonly", lambda: setattr(cet, "calls", 3))
show("no dict", lambda: setattr(cet, "extra", 3))
show("weakref", lambda: weakref.ref(cet)() is cet)

folding = Fixed(-90, "fold")
utc = dt.datetime(2024, 3, 31, 1, 0, tzinfo=folding)
local = folding.fromutc(utc)
show("fromutc fold", lambda: (str(local), local.fold, local.tzname(), m.probe(local)[2]))
show("fromutc again", lambda: (local.fold, local.replace(fold=0).fold, local == local.replace(fold=0)))
show("astimezone fold", lambda: dt.datetime(2024, 1, 1, 6, tzinfo=dt.timezone.utc).astimezone(folding).fold)
show("fromutc wrong tz", lambda: folding.fromutc(moment))


class MyDateTime(dt.datetime):
    pass


sub_local = folding.fromutc(MyDateTime(2024, 3, 31, 1, 0, tzinfo=folding))
show("fromutc subclass", lambda: (type(sub_local).__name__, sub_local.fold))
show("built fold", lambda: [(m.build(cet, f).fold, m.probe(m.build(cet, f))[2]) for f in (0, 1)])


class Named(Fixed):
    def __init__(self, minutes, name):
        self.label = name.lower()

    def tzname(self, when):
        return "Named:" + super().tzname(when)


named = Named(30, "IST")
show("python subclass", lambda: (named.label, named.state(), dt.datetime(2000, 1, 1, tzinfo=named).tzname()))
show("python subclass probe", lambda: m.probe(named))
show("python subclass mro", lambda: [k.__name__ for k in Named.__mro__])


class Slotted(Fixed):
    __slots__ = ("x",)


s = Slotted(0, "Z")
s.x = 5
show("slotted", lambda: (s.x, s.state(), hasattr(s, "__dict__")))

st = m.Static()
show("static", lambda: (type(st).__name__, isinstance(st, dt.tzinfo), m.probe(st)))
show("static aware", lambda: (dt.datetime(2020, 1, 1, tzinfo=st).utcoffset(), dt.datetime(2020, 1, 1, tzinfo=st).tzname()))
show("static base", lambda: m.Static.__base__ is dt.tzinfo)

del cet, moment, named, s, st, local, utc
gc.collect()
print("done")
