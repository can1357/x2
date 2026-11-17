import datetime as dt
import gc
import sys

sys.path.insert(0, sys.argv[1])
import w9_datetime as m


class MyDateTime(dt.datetime):
    pass


tz = dt.timezone(dt.timedelta(hours=-5), "EST")
for obj in (
    dt.date(2024, 2, 29),
    dt.date(1, 1, 1),
    dt.datetime(9999, 12, 31, 23, 59, 59, 999999),
    dt.datetime(2020, 5, 17, 10, 30, 0, 65536, tzinfo=tz, fold=1),
    MyDateTime(1999, 1, 2, 3, 4, 5, 6),
    dt.time(23, 1, 2, 123456, tzinfo=dt.timezone.utc),
    dt.time(fold=1),
    dt.timedelta(days=-3, seconds=-1, microseconds=7),
    dt.timedelta(999999999, 86399, 999999),
    dt.timezone.utc,
    "not a date",
):
    print(type(obj).__name__, str(obj), m.fields(obj))
zone, t, moment = m.build()
gc.collect()
print(repr(zone), str(t), str(moment), m.fields(t), m.fields(moment))
