# tier: 6
# features: sys, traceback, cpython_suite
# expect: stdout
# The default excepthook honours sys.tracebacklimit beyond the C long range: a huge negative
# limit prints only the exception line, a huge positive one is no limit (test_sys).
import io
import sys


def f1():
    1 / 0


def f2():
    f1()


try:
    f2()
except ZeroDivisionError:
    info = sys.exc_info()

for limit in (10, 1, 0, -1, 1 << 1000, -1 << 1000, None, "x"):
    sys.tracebacklimit = limit
    saved, sys.stderr = sys.stderr, io.StringIO()
    try:
        sys.__excepthook__(*info)
        text = sys.stderr.getvalue()
    finally:
        sys.stderr = saved
    print(repr(limit)[:12], [line.split(",")[-1].strip() for line in text.splitlines()
                             if line.startswith("  File")], text.splitlines()[-1])
del sys.tracebacklimit
