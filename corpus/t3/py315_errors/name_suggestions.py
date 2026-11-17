# tier: 3
# features: py315, traceback, nameerror
# expect: stdout
# NameError and ImportError suggestions as rendered by traceback.
# format_exception (with the traceback) lets NameError consult the frame.
import traceback
def last(thunk):
    try:
        thunk()
    except Exception as exc:
        print(traceback.format_exception(exc)[-1].rstrip())
def use_math():
    return math.pi
last(use_math)
def use_sys():
    return sys.argv
last(use_sys)
def typo():
    frozendcit = 1
    return frozendct
last(typo)
last(lambda: frozendic)
last(lambda: sentinal)
last(lambda: ImportCycleErr)
def bad_from():
    from sys import argvv
last(bad_from)
def bad_mod():
    import jsonn
last(bad_mod)
def stdlib_missing():
    import xyzzy_not_stdlib
last(stdlib_missing)
