# tier: 6
# features: zoneinfo, capi
# expect: stdout
# zoneinfo.ZoneInfo is the C type of _zoneinfo over the datetime C API's tzinfo; fold set by
# the C fromutc reaches Python.
import datetime
import pickle
import zoneinfo

ZI = zoneinfo.ZoneInfo
print(ZI.__module__, ZI.__name__, ZI.__base__ is datetime.tzinfo, type(ZI).__name__)
print([k.__name__ for k in ZI.__mro__])
berlin = ZI("Europe/Berlin")
print(berlin, repr(berlin), berlin.key, berlin is ZI("Europe/Berlin"))
summer = datetime.datetime(2024, 7, 1, 12, 30, tzinfo=berlin)
winter = datetime.datetime(2024, 1, 15, 8, tzinfo=berlin)
for moment in (summer, winter):
    print(moment, moment.utcoffset(), moment.dst(), moment.tzname())
utc = datetime.timezone.utc
# 2024-10-27 01:30 UTC is 02:30 CET, the second 02:30 of the night: fold=1.
for hour in (0, 1, 2):
    local = datetime.datetime(2024, 10, 27, hour, 30, tzinfo=utc).astimezone(berlin)
    print(local, local.fold, local.tzname(), local.utcoffset())
ambiguous = datetime.datetime(2024, 10, 27, 2, 30, tzinfo=berlin)
print(ambiguous.utcoffset(), ambiguous.replace(fold=1).utcoffset())
print(berlin.fromutc(datetime.datetime(2024, 10, 27, 1, 30, tzinfo=berlin)).fold)
print(pickle.loads(pickle.dumps(berlin)) is berlin)
fixed = ZI.no_cache("UTC")
print(fixed is not ZI("UTC"), fixed.utcoffset(None), str(fixed))


class Sub(ZI):
    def tzname(self, dt):
        return "sub:" + super().tzname(dt)


sub = Sub("America/New_York")
print(type(sub).__name__, isinstance(sub, ZI), datetime.datetime(2024, 3, 1, tzinfo=sub).tzname())
try:
    ZI("Not/AZone")
except zoneinfo.ZoneInfoNotFoundError as error:
    print(type(error).__name__, error)
try:
    berlin.utcoffset(3)
except AttributeError as error:
    print("AttributeError", error)
