/* The datetime.h field macros read the CPython struct layout of date, datetime, time and
   timedelta objects (x2 fills it in their mirrors), including subclass instances. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <datetime.h>

static PyObject *
fields(PyObject *self, PyObject *obj)
{
    if (PyDateTimeAPI == NULL) {
        PyDateTime_IMPORT;
        if (PyDateTimeAPI == NULL) {
            return NULL;
        }
    }
    if (PyDateTime_Check(obj)) {
        PyObject *tz = PyDateTime_DATE_GET_TZINFO(obj);
        return Py_BuildValue("(siiiiiiiiO)", "datetime", PyDateTime_GET_YEAR(obj),
                             PyDateTime_GET_MONTH(obj), PyDateTime_GET_DAY(obj),
                             PyDateTime_DATE_GET_HOUR(obj), PyDateTime_DATE_GET_MINUTE(obj),
                             PyDateTime_DATE_GET_SECOND(obj), PyDateTime_DATE_GET_MICROSECOND(obj),
                             PyDateTime_DATE_GET_FOLD(obj), tz);
    }
    if (PyDate_Check(obj)) {
        return Py_BuildValue("(siii)", "date", PyDateTime_GET_YEAR(obj),
                             PyDateTime_GET_MONTH(obj), PyDateTime_GET_DAY(obj));
    }
    if (PyTime_Check(obj)) {
        PyObject *tz = PyDateTime_TIME_GET_TZINFO(obj);
        return Py_BuildValue("(siiiiiO)", "time", PyDateTime_TIME_GET_HOUR(obj),
                             PyDateTime_TIME_GET_MINUTE(obj), PyDateTime_TIME_GET_SECOND(obj),
                             PyDateTime_TIME_GET_MICROSECOND(obj), PyDateTime_TIME_GET_FOLD(obj),
                             tz);
    }
    if (PyDelta_Check(obj)) {
        return Py_BuildValue("(siii)", "timedelta", PyDateTime_DELTA_GET_DAYS(obj),
                             PyDateTime_DELTA_GET_SECONDS(obj),
                             PyDateTime_DELTA_GET_MICROSECONDS(obj));
    }
    Py_RETURN_NONE;
}

static PyObject *
build(PyObject *self, PyObject *unused)
{
    if (PyDateTimeAPI == NULL) {
        PyDateTime_IMPORT;
        if (PyDateTimeAPI == NULL) {
            return NULL;
        }
    }
    PyObject *offset = PyDelta_FromDSU(0, 3600, 0);
    if (offset == NULL) {
        return NULL;
    }
    PyObject *zone = PyTimeZone_FromOffset(offset);
    Py_DECREF(offset);
    if (zone == NULL) {
        return NULL;
    }
    PyObject *t = PyTime_FromTimeAndFold(1, 2, 3, 4, 1);
    PyObject *dt = PyDateTime_FromDateAndTimeAndFold(2001, 2, 3, 4, 5, 6, 7, 1);
    if (t == NULL || dt == NULL) {
        Py_XDECREF(t);
        Py_XDECREF(dt);
        Py_DECREF(zone);
        return NULL;
    }
    return Py_BuildValue("(NNN)", zone, t, dt);
}

static PyMethodDef methods[] = {
    {"fields", fields, METH_O, NULL},
    {"build", build, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w9_datetime", NULL, 0, methods, NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_w9_datetime(void)
{
    return PyModule_Create(&module);
}
