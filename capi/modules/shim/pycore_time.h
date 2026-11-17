// x2 shim for CPython's internal pycore_time.h (ADR 0082): the deadline helpers and the
// rounding modes vendored modules use, as Python/pytime.c defines them.
#ifndef X2_SHIM_PYCORE_TIME_H
#define X2_SHIM_PYCORE_TIME_H

#include <time.h>

typedef enum {
    _PyTime_ROUND_FLOOR=0,
    _PyTime_ROUND_CEILING=1,
    _PyTime_ROUND_HALF_EVEN=2,
    _PyTime_ROUND_UP=3,
    _PyTime_ROUND_TIMEOUT = _PyTime_ROUND_UP
} _PyTime_round_t;

// t1 + t2, clamped to [PyTime_MIN; PyTime_MAX].
static inline PyTime_t
_PyTime_Add(PyTime_t t1, PyTime_t t2)
{
    if (t2 > 0 && t1 > PyTime_MAX - t2) {
        return PyTime_MAX;
    }
    if (t2 < 0 && t1 < PyTime_MIN - t2) {
        return PyTime_MIN;
    }
    return t1 + t2;
}

// t / k rounded away from zero.
static inline PyTime_t
_x2_pytime_divide_round_up(const PyTime_t t, const PyTime_t k)
{
    if (t >= 0) {
        PyTime_t q = t / k;
        if (t % k) {
            q += 1;
        }
        return q;
    }
    PyTime_t q = t / k;
    if (t % k) {
        q -= 1;
    }
    return q;
}

// Nanoseconds to milliseconds with the given rounding.
static inline PyTime_t
_PyTime_AsMilliseconds(PyTime_t ns, _PyTime_round_t round)
{
    const PyTime_t k = 1000 * 1000;
    if (round == _PyTime_ROUND_HALF_EVEN) {
        PyTime_t x = ns / k;
        PyTime_t r = ns % k;
        PyTime_t abs_r = Py_ABS(r);
        if (abs_r > k / 2 || (abs_r == k / 2 && (Py_ABS(x) & 1))) {
            x += ns >= 0 ? 1 : -1;
        }
        return x;
    }
    if (round == _PyTime_ROUND_CEILING) {
        return ns >= 0 ? _x2_pytime_divide_round_up(ns, k) : ns / k;
    }
    if (round == _PyTime_ROUND_FLOOR) {
        return ns >= 0 ? ns / k : _x2_pytime_divide_round_up(ns, k);
    }
    return _x2_pytime_divide_round_up(ns, k);
}

// The monotonic deadline TIMEOUT nanoseconds from now.
static inline PyTime_t
_PyDeadline_Init(PyTime_t timeout)
{
    PyTime_t now;
    (void)PyTime_MonotonicRaw(&now);
    return _PyTime_Add(now, timeout);
}

// Nanoseconds left until DEADLINE (negative once it passed).
static inline PyTime_t
_PyDeadline_Get(PyTime_t deadline)
{
    PyTime_t now;
    (void)PyTime_MonotonicRaw(&now);
    return deadline - now;
}

// A Python int for a time_t.
static inline PyObject *
_PyLong_FromTime_t(time_t t)
{
    return PyLong_FromLongLong((long long)t);
}

#endif
