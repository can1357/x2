/* A stand-in extension: built with -bundle -undefined dynamic_lookup (macOS) or -shared
   (Linux), it resolves the ten symbols in the executable that dlopen()s it. */
#include <stdio.h>

long Py_SpikeAdd(long, long);
long PyUnicode_SpikeLength(const char *);
long PyArg_SpikeSum(int, ...);
long _Py_SpikeDealloc(long);
int _PyX2_SpikeHelper(void);
long PyLong_SpikeDouble(long);
int PyErr_SpikeUnused(void);
double PyFloat_SpikeHalf(double);
extern long PySpike_Data[4];
extern const long PySpike_Const;

int
spike_entry(void)
{
    PySpike_Data[0] = 10;
    long sum = Py_SpikeAdd(1, 2) + PyUnicode_SpikeLength("abcd") + PyArg_SpikeSum(3, 1, 2, 3) +
               _Py_SpikeDealloc(5) + _PyX2_SpikeHelper() + PyLong_SpikeDouble(4) +
               PyErr_SpikeUnused() + PySpike_Data[0] + PySpike_Data[3] + PySpike_Const;
    double half = PyFloat_SpikeHalf(3.0);
    printf("spike: sum=%ld half=%.1f\n", sum, half);
    return sum == 3 + 4 + 6 + 5 + 42 + 8 - 1 + 10 + 4 + 7 && half == 1.5 ? 0 : 1;
}
