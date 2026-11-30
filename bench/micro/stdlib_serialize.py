"""Serialization: json, pickle, copy, csv.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import copy
import csv
import io
import json
import pickle

_obj = {'value': 12345, 'name': 'abc', 'items': [1, 2.5, 'x', None, True], 'nested': {'a': 1}}
_js = json.dumps(_obj)
_pk = pickle.dumps(_obj)
_fl = [1.0] * 2000; _pfl = pickle.dumps((_fl, 7))


def json_dumps_small(n):
    f = json.dumps
    for i in range(n // 4): f(_obj)
    return f(_obj)


def json_loads_small(n):
    f = json.loads
    for i in range(n // 4): f(_js)
    return f(_js)


def json_dumps_indent_sortkeys(n):
    f = json.dumps
    for i in range(n // 20): f(_obj, indent=2, sort_keys=True)
    return f(_obj, indent=2, sort_keys=True)


def pickle_dumps_small(n):
    f = pickle.dumps
    for i in range(n // 4): f(_obj)
    return f(_obj)


def pickle_loads_small(n):
    f = pickle.loads
    for i in range(n // 4): f(_pk)
    return f(_pk)


def pickle_dumps_2000_floats(n):
    f = pickle.dumps
    for i in range(n // 400): f((_fl, i))
    return f((_fl, 7))[-40:]


def pickle_loads_2000_floats(n):
    f = pickle.loads
    for i in range(n // 400): f(_pfl)
    return f(_pfl)[1]


def copy_copy_deepcopy(n):
    c = copy.copy; d = copy.deepcopy
    for i in range(n // 20): c(_obj); d(_obj)
    return d(_obj)


def csv_write_read(n):
    for i in range(n // 200):
        s = io.StringIO(); w = csv.writer(s); w.writerows([[1, 'a', 2.5]] * 10); s.seek(0); list(csv.reader(s))
    s.seek(0)
    return list(csv.reader(s))


KERNELS = (
    (json_dumps_small, 27_000),
    (json_loads_small, 41_000),
    (json_dumps_indent_sortkeys, 91_000),
    (pickle_dumps_small, 62_000),
    (pickle_loads_small, 76_000),
    (pickle_dumps_2000_floats, 240_000),
    (pickle_loads_2000_floats, 140_000),
    (copy_copy_deepcopy, 68_000),
    (csv_write_read, 380_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
