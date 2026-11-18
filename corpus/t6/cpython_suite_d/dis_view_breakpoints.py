# tier: 6
# features: dis, pdb, inspect, cpython_suite
# expect: stdout
# What pdb and inspect read from dis on any implementation's code objects: the first
# executable line after RESUME (function-name breakpoints), line starts in f_lasti units,
# _varname_from_oparg's fast-locals-plus order and the globals getclosurevars finds
# (test_pdb, test_inspect).
import inspect
import pdb
import sys


def plain(x):
    """Doc."""
    y = x + 1
    return y


def closure(a, b):
    c = a
    def inner():
        return a + c
    return inner


def generator(n):

    for i in range(n):
        yield i


async def coroutine(x):
    await x


class K:
    def method(self):
        return self.attr


for function in (plain, closure, closure(1, 2), generator, coroutine, K.method):
    code = function.__code__
    print(function.__name__, pdb.find_first_executable_line(code) - code.co_firstlineno)

code = closure.__code__
names = code.co_varnames + tuple(n for n in code.co_cellvars if n not in code.co_varnames)
print([code._varname_from_oparg(i) for i in range(len(names))] == list(names))
print([closure(1, 2).__code__._varname_from_oparg(i) for i in range(2)])


def where():
    frame = sys._getframe()
    return pdb.lasti2lineno(frame.f_code, frame.f_lasti) == frame.f_lineno


def uses():
    print(K.attribute, len, unbound_name)

found = inspect.getclosurevars(uses)
print(where(), sorted(found.globals), sorted(found.builtins), sorted(found.unbound))
