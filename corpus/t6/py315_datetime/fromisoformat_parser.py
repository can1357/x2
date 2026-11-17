# tier: 6
# features: py315, datetime
# expect: stdout
# The C accelerator's ISO 8601 parser: separators, week dates, fractions, offsets, quirks.
from datetime import date, time, datetime

class D(date): pass
class T(time): pass
class DT(datetime): pass

DATES = ["2026-11-17", "20261117", "2026-W01", "2026W01", "2026-W53", "2020-W53-7", "2026W537",
         "2026-W00-1", "2026-W10-8", "0000-01-01", "9999-12-31", "2026-02-29", "2024-02-29",
         "20261117xx", "2026-11-1", "2026/11/17", "2026-11-17 ", "2026-11", "2026W1", "\udc80"]
TIMES = ["12", "1230", "123045", "12:30:45.5", "12:30:45,123456789", "12:30:45.", "12.5",
         "12:30.5", "T12:30", "12:30Z", "12:30z", "12:30+01", "12:30-0130", "12:30+01:30:15.25",
         "12:30+01:3", "12:30:45:1", "12:3045", "1230:45", "24:00:00.000", "24:00:00.000001",
         "12:30+23:59:59.999999", "12:30-00:00", "12:30+00:60", "", "T", "12:30\x00",
         "12:30:45.1234567890123", "12:30+05:30Z", "١٢:30"]
DATETIMES = ["2026-11-17T12:30", "2026-11-17 12:30:45.5+02:00", "20261117T123045Z",
             "2026-W47-2T12", "2026W472T1230", "2026W47T1230", "2026-W47T12", "2026-W47-212",
             "2026-11-17\udc8012:00", "2026-11-17\u00e912:00", "2026-11-17\u20ac12:00",
             "2026-11-17\U0001f60012:00", "2026-11-17", "2026-11-17T", "2026-11-17T24:00",
             "2026-02-28T24:00", "2024-02-29T24:00", "2026-11-31T24:00", "2026-13-01T24:00",
             "2026-11-17T24:00:00.1", "2026-11-17T12:30+24:00", "2026-11-17T12:30-23:59",
             "2026-W47-", "2026-11-17T12:30:45.123+05:30:15", "9999-12-31T24:00", "2026"]

def show(cls, text):
    try:
        print(cls.__name__, ascii(text), repr(cls.fromisoformat(text)))
    except ValueError as exc:
        print(cls.__name__, ascii(text), "ValueError", ascii(str(exc)))

for text in DATES:
    show(date, text)
for text in TIMES:
    show(time, text)
for text in DATETIMES:
    show(datetime, text)
for cls, text in [(D, "2026-11-17"), (T, "12:30Z"), (DT, "2026-11-17T24:00"), (DT, "2026-01-01")]:
    value = cls.fromisoformat(text)
    print(type(value).__name__, value)
for bad in (None, b"2026-11-17", 20261117):
    for cls in (date, time, datetime):
        try:
            cls.fromisoformat(bad)
        except TypeError as exc:
            print(cls.__name__, exc)
print(time.fromisoformat("12:00-00:00").tzinfo is datetime.fromisoformat("2026-01-01T00Z").tzinfo)
print(date.fromisoformat.__doc__, time.fromisoformat.__text_signature__)
