# cython: language_level=3
"""Typed memoryviews over bytearray, array.array (buffer protocol) and Cython arrays; a buffer
exporter."""

import array
from cython.view cimport array as cvarray
from cpython.buffer cimport PyBUF_FORMAT, PyBUF_ND, PyBUF_STRIDES


def total(double[:] values):
    cdef double acc = 0
    cdef Py_ssize_t i
    for i in range(values.shape[0]):
        acc += values[i]
    return acc


def scale(double[:] values, double k):
    cdef Py_ssize_t i
    for i in range(values.shape[0]):
        values[i] *= k


def bump(unsigned char[:] data):
    cdef Py_ssize_t i
    for i in range(data.shape[0]):
        data[i] = (data[i] + 1) % 256
    return data.shape[0]


def matrix(int rows, int cols):
    cdef int[:, :] m = cvarray(shape=(rows, cols), itemsize=sizeof(int), format="i")
    cdef int r, c
    for r in range(rows):
        for c in range(cols):
            m[r, c] = r * cols + c
    return m


def transpose_sum(int[:, :] m):
    cdef int[:, :] t = m.T
    cdef long acc = 0
    cdef int r, c
    for r in range(t.shape[0]):
        for c in range(t.shape[1]):
            acc += t[r, c] * (r + 1)
    return acc, t.shape[0], t.shape[1]


def new_doubles(n):
    # `cimport cpython.array` (Cython's arrayobject struct) is not supported: x2's array.array
    # is opaque to C (ADR 0055); typed memoryviews over it use the buffer protocol only.
    a = array.array("d", range(n))
    cdef double[:] view = a
    view[0] = -1.0
    return a


cdef char *FORMAT = "d"


cdef class Grid:
    cdef double[6] data
    cdef Py_ssize_t shape[2]
    cdef Py_ssize_t strides[2]
    cdef int exports

    def __cinit__(self):
        cdef int i
        for i in range(6):
            self.data[i] = i * 0.5
        self.shape[0] = 2
        self.shape[1] = 3
        self.strides[0] = 3 * sizeof(double)
        self.strides[1] = sizeof(double)
        self.exports = 0

    def __getbuffer__(self, Py_buffer *buffer, int flags):
        buffer.buf = <char *>self.data
        if flags & PyBUF_FORMAT:
            buffer.format = FORMAT
        else:
            buffer.format = NULL
        buffer.internal = NULL
        buffer.itemsize = sizeof(double)
        buffer.len = 6 * sizeof(double)
        buffer.ndim = 2
        buffer.obj = self
        buffer.readonly = 0
        buffer.shape = self.shape
        buffer.strides = self.strides
        buffer.suboffsets = NULL
        self.exports += 1

    def __releasebuffer__(self, Py_buffer *buffer):
        self.exports -= 1

    @property
    def exports(self):
        return self.exports
