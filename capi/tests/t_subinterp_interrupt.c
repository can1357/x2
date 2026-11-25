/* `_x2.interrupt` ending C code blocked in a system call with the GIL released (ADR 0209):
   the read fails with EINTR and the extension's retry loop raises KeyboardInterrupt from
   PyErr_CheckSignals (or reports it through PyOS_InterruptOccurred). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <errno.h>
#include <unistd.h>

/* Reads one byte from the descriptor with the GIL released, retrying EINTR after
   PyErr_CheckSignals as C extensions conventionally do. Counts the EINTRs in *eintrs. */
static PyObject *
read_with_check(PyObject *arg, int use_interrupt_occurred, long *eintrs)
{
    int fd = PyLong_AsInt(arg);
    if (fd == -1 && PyErr_Occurred()) {
        return NULL;
    }
    char byte;
    ssize_t n;
    int error;
    for (;;) {
        Py_BEGIN_ALLOW_THREADS
        n = read(fd, &byte, 1);
        error = errno;
        Py_END_ALLOW_THREADS
        if (n >= 0) {
            break;
        }
        if (error != EINTR) {
            errno = error;
            return PyErr_SetFromErrno(PyExc_OSError);
        }
        ++*eintrs;
        if (use_interrupt_occurred) {
            if (PyOS_InterruptOccurred()) {
                PyErr_SetNone(PyExc_KeyboardInterrupt);
                return NULL;
            }
        }
        else if (PyErr_CheckSignals() < 0) {
            return NULL;
        }
    }
    return PyBytes_FromStringAndSize(&byte, n);
}

static long eintr_count = 0;

static PyObject *
blocking_read(PyObject *module, PyObject *arg)
{
    return read_with_check(arg, 0, &eintr_count);
}

static PyObject *
blocking_read_occurred(PyObject *module, PyObject *arg)
{
    return read_with_check(arg, 1, &eintr_count);
}

static PyObject *
eintrs(PyObject *module, PyObject *unused)
{
    return PyLong_FromLong(eintr_count);
}

/* PyErr_CheckSignals and PyOS_InterruptOccurred with nothing pending. */
static PyObject *
quiet_checks(PyObject *module, PyObject *unused)
{
    if (PyErr_CheckSignals() < 0) {
        return NULL;
    }
    return PyLong_FromLong(PyOS_InterruptOccurred());
}

static PyMethodDef methods[] = {
    {"blocking_read", blocking_read, METH_O, NULL},
    {"blocking_read_occurred", blocking_read_occurred, METH_O, NULL},
    {"eintrs", eintrs, METH_NOARGS, NULL},
    {"quiet_checks", quiet_checks, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyModuleDef_Slot slots[] = {
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_subinterp_interrupt",
    .m_size = 0,
    .m_methods = methods,
    .m_slots = slots,
};

PyMODINIT_FUNC
PyInit_t_subinterp_interrupt(void)
{
    return PyModuleDef_Init(&module_def);
}
