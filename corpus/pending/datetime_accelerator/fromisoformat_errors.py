# tier: 6
# features: py315, datetime
# expect: stdout
# fromisoformat in 3.15 rejects malformed components with clean errors.
from datetime import date, time, datetime
cases = [
    (date, "2026-11-17"), (date, "2026-1-17"), (date, "２０２６-11-17"), (date, "2026-W47-2"),
    (date, "2026W472"), (date, "+026-11-17"), (date, "2026-13-01"), (date, "2026-00-10"),
    (time, "12:30"), (time, "24:00"), (time, "24:00:01"), (time, "12:3"), (time, "12:30:00+25:00"),
    (time, "12:30:00+05:60"), (time, "1２:30"), (time, "12:30:00.1234567"),
    (datetime, "2026-11-17T24:00"), (datetime, "2026-11-17T12:00+01:00"), (datetime, "2026-12-31T24:00"),
    (datetime, "2026-11-17T12:00+24:00"), (datetime, "2026-11-17 12"), (datetime, "2026-11-17T1"),
]
for cls, text in cases:
    try:
        print(cls.__name__, ascii(text), "->", cls.fromisoformat(text))
    except ValueError as exc:
        print(cls.__name__, ascii(text), "ValueError", ascii(str(exc)))
