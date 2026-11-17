/* The datetime C API as numpy uses it: PyDateTime_IMPORT (the datetime.datetime_CAPI capsule),
   the type checks, the constructors and PyDateTime_TimeZone_UTC. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <datetime.h>

static PyObject *
imported(PyObject *self, PyObject *unused)
{
    PyDateTime_IMPORT;
    if (PyDateTimeAPI == NULL) {
        return NULL;
    }
    return Py_NewRef(Py_True);
}

static PyObject *
kinds(PyObject *self, PyObject *obj)
{
    return Py_BuildValue("(iiiiii)", PyDate_Check(obj), PyDate_CheckExact(obj),
                         PyDateTime_Check(obj), PyDateTime_CheckExact(obj), PyDelta_Check(obj),
                         PyTZInfo_Check(obj));
}

static PyObject *
make(PyObject *self, PyObject *unused)
{
    PyObject *date = PyDate_FromDate(2024, 2, 29);
    PyObject *moment = PyDateTime_FromDateAndTime(1999, 12, 31, 23, 59, 58, 123456);
    PyObject *delta = PyDelta_FromDSU(-1, 3600, 5);
    if (date == NULL || moment == NULL || delta == NULL) {
        Py_XDECREF(date);
        Py_XDECREF(moment);
        Py_XDECREF(delta);
        return NULL;
    }
    return Py_BuildValue("(NNN)", date, moment, delta);
}

static PyObject *
utc(PyObject *self, PyObject *unused)
{
    return Py_NewRef(PyDateTime_TimeZone_UTC);
}

static PyObject *
bad_date(PyObject *self, PyObject *unused)
{
    return PyDate_FromDate(2023, 2, 30);
}

static PyMethodDef methods[] = {
    {"imported", imported, METH_NOARGS, NULL},
    {"kinds", kinds, METH_O, NULL},
    {"make", make, METH_NOARGS, NULL},
    {"utc", utc, METH_NOARGS, NULL},
    {"bad_date", bad_date, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_datetime", NULL, 0, methods, NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_datetime(void)
{
    return PyModule_Create(&module);
}
