# tier: 6
# features: gc, generators, subprocess, cpython_suite
# expect: stdout
# `gc.collect()` counts the cyclic garbage it finalizes and frees in the same collection: a
# generator suspended inside `except` (its frame, the exception and its traceback form a
# cycle) is counted, and only once; a suspended generator off any cycle is not. Run in a
# child interpreter: the count is the collector's own business there.
import subprocess
import sys

CODE = """
import gc
def suspended_in_except():
    error = ValueError()
    try:
        raise error
    except ValueError:
        yield 1
def suspended_plain():
    value = ValueError()
    yield value
gc.collect()
generator = suspended_in_except()
next(generator)
del generator
print(gc.collect() > 0)
print(gc.collect())
generator = suspended_plain()
next(generator)
del generator
print(gc.collect())
"""
done = subprocess.run([sys.executable, "-c", CODE], capture_output=True, text=True)
print(done.returncode, done.stdout.split(), repr(done.stderr))
