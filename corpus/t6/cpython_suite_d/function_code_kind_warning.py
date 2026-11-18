# tier: 6
# features: functions, warnings, cpython_suite
# expect: stdout
# Assigning a function a code object of another kind (plain, generator, coroutine, async
# generator) warns with DeprecationWarning at the assignment (test_funcattrs
# test_invalid___code___assignment); same-kind assignments and errors are unchanged.
import warnings


def A(): pass
def B(): yield
async def C(): yield
async def D(x): await x
def E(a): return a


with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    for src in (A, B, C, D):
        for dst in (A, B, C, D):
            if src is not dst:
                prev = dst.__code__
                dst.__code__ = src.__code__
                dst.__code__ = prev
    E.__code__ = A.__code__
print(len(caught), sorted({str(w.message) for w in caught}),
      sorted({w.category.__name__ for w in caught}), sorted({w.lineno for w in caught}))
with warnings.catch_warnings():
    warnings.simplefilter("error")
    try:
        A.__code__ = B.__code__
    except DeprecationWarning as error:
        print("error filter:", error, A.__code__ is not B.__code__)
