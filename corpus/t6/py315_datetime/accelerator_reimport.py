# tier: 6
# features: datetime
# expect: stdout
# _datetime survives re-import; its classes are immutable, and fromisoformat needs no _pydatetime.
import sys
for _ in range(3):
    import _datetime
    print(_datetime.date.max > _datetime.date.min, _datetime.timezone.utc.utcoffset(None))
    del sys.modules["_datetime"]
import datetime
for cls in (datetime.date, datetime.time, datetime.datetime, datetime.timedelta,
            datetime.tzinfo, datetime.timezone):
    try:
        cls.extra = 1
    except TypeError:
        print(cls.__name__, "immutable", hasattr(cls, "extra"))
saved = sys.modules.get("_pydatetime")
sys.modules["_pydatetime"] = None
try:
    print(repr(datetime.datetime.fromisoformat("2026-11-17T12:00+02:00")))
    print(repr(datetime.time.fromisoformat("12:00:01.5-01:30")), datetime.datetime(2026, 1, 2, 3))
    print(repr(datetime.datetime(2026, 1, 2, 3, 4, 5, 6, fold=1)))
finally:
    sys.modules["_pydatetime"] = saved
class Sub(datetime.datetime):
    pass
print(repr(Sub(2026, 1, 1)), repr(Sub.fromisoformat("2026-02-03")), type(Sub.fromisoformat("2026-02-03")).__name__)
