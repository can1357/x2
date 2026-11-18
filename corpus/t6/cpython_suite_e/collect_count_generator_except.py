# tier: 6
# features: gc, generators, subprocess, cpython_suite
# expect: stdout
# `gc.collect()` counts what CPython's collector frees for a suspended generator: the frame
# object of a generator does not own the generator, so a generator suspended inside `except`
# (its locals keep the exception, whose traceback holds the frame) is freed outside the cycle
# and the count is the exception, its traceback and the frame. A generator whose own locals
# refer to it is closed by its finalizer, which breaks that cycle: CPython counts nothing.
# Run in a child interpreter: the count is the collector's own business there.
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


def self_referencing():
    box = []
    box.append((yield))
    yield 2


def run(make, frame=False):
    gc.collect()
    generator = make()
    next(generator)
    if frame:
        generator.gi_frame.f_lineno
    del generator
    return gc.collect(), gc.collect()


print(run(suspended_in_except))
print(run(suspended_in_except, frame=True))
print(run(suspended_plain))
print(run(suspended_plain, frame=True))

gc.collect()
generator = self_referencing()
next(generator)
generator.send(generator)
del generator
print((gc.collect(), gc.collect()))
"""
done = subprocess.run([sys.executable, "-c", CODE], capture_output=True, text=True)
print(done.returncode, done.stdout.splitlines(), repr(done.stderr))
