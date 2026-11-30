"""Diagnostics and command lines: logging, warnings, traceback, argparse.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import argparse
import io
import logging
import traceback
import warnings

# The logger outlives a run that a benchmark worker repeats: it gets one handler each time.
_log = logging.getLogger('x2.micro'); _log.handlers.clear(); _log.setLevel(logging.INFO); _log.addHandler(logging.StreamHandler(io.StringIO())); _log.propagate = False
_ap = argparse.ArgumentParser(); _ap.add_argument('--n', type=int); _ap.add_argument('f')


def logging_debug_disabled(n):
    d = _log.debug
    for i in range(n): d('x %d', i)
    return _log.isEnabledFor(logging.DEBUG)


def logging_info_stream(n):
    f = _log.info
    for i in range(n // 50): f('x %d', i)
    return _log.handlers[0].stream.getvalue()[-8:]


def traceback_format_exc(n):
    for i in range(n // 1000):
        try: 1 / 0
        except ZeroDivisionError: traceback.format_exc()
    try: 1 / 0
    except ZeroDivisionError: return traceback.format_exc().splitlines()[-1]


def warnings_catch(n):
    for i in range(n // 100):
        with warnings.catch_warnings(): warnings.simplefilter('ignore'); warnings.warn('x')
    return n


def argparse_parse(n):
    for i in range(n // 1000): _ap.parse_args(['--n', '3', 'x'])
    return _ap.parse_args(['--n', '3', 'x'])


KERNELS = (
    (logging_debug_disabled, 130_000),
    (logging_info_stream, 140_000),
    (traceback_format_exc, 320_000),
    (warnings_catch, 870_000),
    (argparse_parse, 2_000_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
