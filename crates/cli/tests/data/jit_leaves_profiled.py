"""Leaf calls keep the profiler's view: once a profile function is set, compiled code that
called leaf bodies directly (baseline sites, traces) reports every native call as
`c_call`/`c_return`, and a raising leaf as `c_exception`."""

import math
import sys
import zlib


def work(n):
    total = 0
    for i in range(n):
        total += zlib.crc32(b"abc", i) & 1
        total += len(b"Word".upper()) + (math.sqrt(i) > 20.0)
        try:
            total += math.log(i % 50 - 0.5) > 1.0
        except ValueError:
            total += 1
    return total


events = {}


def profile(frame, event, arg):
    if event.startswith("c_"):
        key = (event, getattr(arg, "__name__", "?"))
        events[key] = events.get(key, 0) + 1


print(work(2000))
sys.setprofile(profile)
result = work(50)
sys.setprofile(None)
print(result)
for key in sorted(events):
    if key[1] in ("crc32", "upper", "sqrt", "log"):
        print(key, events[key])
