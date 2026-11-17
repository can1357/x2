# cython: language_level=3
"""Typed functions, C-level exceptions, overflow checks and fused types."""

cimport cython
from libc.math cimport sqrt

class AppError(ValueError):
    pass


cdef int checked_div(int a, int b) except? -1:
    if b == 0:
        raise ZeroDivisionError("checked_div by zero")
    return a // b


def div(int a, int b):
    return checked_div(a, b)


def fib(int n):
    cdef long long a = 0, b = 1, i
    if n < 0:
        raise AppError(f"negative n: {n}")
    for i in range(n):
        a, b = b, a + b
    return a


def mean(list values not None):
    cdef double total = 0
    cdef Py_ssize_t count = 0
    for v in values:
        total += v
        count += 1
    if count == 0:
        raise ValueError("mean of empty list")
    return total / count


ctypedef fused number:
    int
    double


cpdef number square(number x):
    return x * x


def hypot(double a, double b):
    return sqrt(a * a + b * b)


@cython.cdivision(False)
def pymod(long a, long b):
    return a % b


def to_char(int c):
    cdef unsigned char x = c
    return x


def strings(str s, bytes b):
    cdef Py_ssize_t n = len(s)
    return s.upper(), b[::-1], n, s.encode("utf-8"), b.decode("latin-1")


def kwonly(a, *, b=2, **kw):
    return a, b, sorted(kw.items())


def varargs(*args):
    return len(args), args[-1] if args else None


def catch(func, *args):
    try:
        return "ok", func(*args)
    except AppError as e:
        return "AppError", str(e)
    except (ZeroDivisionError, OverflowError) as e:
        return type(e).__name__, str(e)
    finally:
        pass


def reraise():
    try:
        raise KeyError("inner")
    except KeyError as e:
        raise RuntimeError("outer") from e
