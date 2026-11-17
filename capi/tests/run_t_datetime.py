import datetime
import sys

sys.path.insert(0, sys.argv[1])
import t_datetime as m

print(m.imported(), type(datetime.datetime_CAPI).__name__)
d, dt, delta = m.make()
print(repr(d), repr(dt), repr(delta))
print(m.utc() is datetime.timezone.utc)


class MyDate(datetime.date):
    pass


for obj in (d, dt, delta, datetime.timezone.utc, MyDate(2000, 1, 1), 3):
    print(type(obj).__name__, m.kinds(obj))
try:
    m.bad_date()
except ValueError as e:
    print("ValueError", e)
