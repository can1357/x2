"""Dates and times: datetime, timedelta, time, calendar.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import calendar
import datetime
import time as _time


def datetime_now(n):
    f = datetime.datetime.now
    for i in range(n // 2): f()
    return type(f()).__name__


def datetime_arith_cmp(n):
    a = datetime.datetime(2024, 1, 1); d = datetime.timedelta(seconds=61)
    for i in range(n // 2): (a + d) > a
    return a + d


def datetime_isoformat_strftime(n):
    a = datetime.datetime(2024, 1, 1, 12, 30, 5)
    for i in range(n // 10): a.isoformat(); a.strftime('%Y-%m-%d %H:%M:%S')
    return a.isoformat(), a.strftime('%Y-%m-%d %H:%M:%S')


def datetime_fromisoformat_strptime(n):
    f = datetime.datetime.fromisoformat; p = datetime.datetime.strptime
    for i in range(n // 20): f('2024-01-01T12:30:05'); p('2024-01-01', '%Y-%m-%d')
    return f('2024-01-01T12:30:05'), p('2024-01-01', '%Y-%m-%d')


def time_time_perf_counter(n):
    t = _time.time; p = _time.perf_counter
    for i in range(n): t(); p()
    return t() > 0, p() > 0


def time_strftime_localtime(n):
    for i in range(n // 10): _time.strftime('%Y-%m-%d', _time.localtime(0))
    return len(_time.strftime('%Y-%m-%d', _time.localtime(0)))


def calendar_monthrange_timegm(n):
    for i in range(n // 10): calendar.monthrange(2024, 2); calendar.timegm((2024, 1, 1, 0, 0, 0))
    return calendar.monthrange(2024, 2), calendar.timegm((2024, 1, 1, 0, 0, 0))


KERNELS = (
    (datetime_now, 13_000),
    (datetime_arith_cmp, 18_000),
    (datetime_isoformat_strftime, 55_000),
    (datetime_fromisoformat_strptime, 92_000),
    (time_time_perf_counter, 130_000),
    (time_strftime_localtime, 100_000),
    (calendar_monthrange_timegm, 130_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
