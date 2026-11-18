/* Locks an extension written for both CPython builds uses unconditionally (ADR 0123): PyMutex
   held across a GIL release while other threads contend for it, the Py_BEGIN_CRITICAL_SECTION*
   macros and the PyCriticalSection* functions (empty in a GIL build), and a Py_mod_gil slot. */

#include <Python.h>
#include <sched.h>

static PyMutex counter_mutex;
static long counter;

/* Adds n to the counter, one read-yield-write step at a time under the mutex, releasing the
   GIL in the middle of each step so another thread contends for the mutex. */
static PyObject *
mutex_add(PyObject *module, PyObject *arg)
{
    long n = PyLong_AsLong(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    for (long i = 0; i < n; i++) {
        PyMutex_Lock(&counter_mutex);
        long seen = counter;
        Py_BEGIN_ALLOW_THREADS
        sched_yield();
        Py_END_ALLOW_THREADS
        counter = seen + 1;
        PyMutex_Unlock(&counter_mutex);
    }
    return PyLong_FromLong(counter);
}

static PyObject *
mutex_state(PyObject *module, PyObject *unused)
{
    return Py_BuildValue("(li)", counter, PyMutex_IsLocked(&counter_mutex));
}

/* Appends tag*1000 + i for i in range(n) to items inside a critical section on items. */
static PyObject *
section_append(PyObject *module, PyObject *args)
{
    PyObject *items;
    long tag, n;
    if (!PyArg_ParseTuple(args, "O!ll", &PyList_Type, &items, &tag, &n)) {
        return NULL;
    }
    int failed = 0;
    Py_BEGIN_CRITICAL_SECTION(items);
    for (long i = 0; i < n && !failed; i++) {
        PyObject *value = PyLong_FromLong(tag * 1000 + i);
        failed = value == NULL || PyList_Append(items, value) < 0;
        Py_XDECREF(value);
    }
    Py_END_CRITICAL_SECTION();
    if (failed) {
        return NULL;
    }
    return PyLong_FromSsize_t(PyList_Size(items));
}

/* Swaps the first items of two lists inside a two-object critical section. */
static PyObject *
section_swap(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "O!O!", &PyList_Type, &a, &PyList_Type, &b)) {
        return NULL;
    }
    int ok;
    Py_BEGIN_CRITICAL_SECTION2(a, b);
    ok = PyList_Size(a) > 0 && PyList_Size(b) > 0;
    if (ok) {
        PyObject *first = Py_NewRef(PyList_GetItem(a, 0));
        PyObject *second = Py_NewRef(PyList_GetItem(b, 0));
        PyList_SetItem(a, 0, second);
        PyList_SetItem(b, 0, first);
    }
    Py_END_CRITICAL_SECTION2();
    return PyBool_FromLong(ok);
}

/* The explicit functions and the mutex forms: the mutexes stay unlocked in a GIL build. */
static PyObject *
section_functions(PyObject *module, PyObject *op)
{
    PyMutex m1 = {0}, m2 = {0};
    PyCriticalSection one;
    PyCriticalSection_Begin(&one, op);
    PyCriticalSection_End(&one);
    PyCriticalSection2 two;
    PyCriticalSection2_Begin(&two, op, op);
    PyCriticalSection2_End(&two);
    PyCriticalSection_BeginMutex(&one, &m1);
    int inside_one = PyMutex_IsLocked(&m1);
    PyCriticalSection_End(&one);
    PyCriticalSection2_BeginMutex(&two, &m1, &m2);
    int inside_two = PyMutex_IsLocked(&m1) + PyMutex_IsLocked(&m2);
    PyCriticalSection2_End(&two);
    int inside_macro;
    Py_BEGIN_CRITICAL_SECTION_MUTEX(&m1);
    inside_macro = PyMutex_IsLocked(&m1);
    Py_END_CRITICAL_SECTION();
#ifdef Py_GIL_DISABLED
    int gil_disabled = 1;
#else
    int gil_disabled = 0;
#endif
    return Py_BuildValue("(iiiiii)", inside_one, inside_two, inside_macro,
                         PyMutex_IsLocked(&m1), PyMutex_IsLocked(&m2), gil_disabled);
}

static PyMethodDef methods[] = {
    {"mutex_add", mutex_add, METH_O, NULL},
    {"mutex_state", mutex_state, METH_NOARGS, NULL},
    {"section_append", section_append, METH_VARARGS, NULL},
    {"section_swap", section_swap, METH_VARARGS, NULL},
    {"section_functions", section_functions, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static PyModuleDef_Slot slots[] = {
    {Py_mod_gil, Py_MOD_GIL_NOT_USED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_ft_locks", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_t_ft_locks(void)
{
    return PyModuleDef_Init(&module_def);
}
