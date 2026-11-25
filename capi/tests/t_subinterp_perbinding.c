/* Per-binding writable static data for Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED
   extensions in non-checking subinterpreters (ADR 0205). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <time.h>
#include <unistd.h>

/* Once-per-process guard (like numpy's `static int module_loaded`), a .bss counter, a
   non-zero .data counter, and a cached PyObject*. All four live in this image's writable
   static data and become per-binding in non-checking subinterpreters. */
static int module_loaded = 0;
static long bss_counter = 0;
static long data_counter = 100;
static PyObject *cached = NULL;

static PyObject *
bump(PyObject *module, PyObject *unused)
{
    bss_counter++;
    data_counter += 10;
    return Py_BuildValue("(ll)", bss_counter, data_counter);
}

static PyObject *
get_cached(PyObject *module, PyObject *unused)
{
    return Py_NewRef(cached);
}

static PyObject *
interp_id(PyObject *module, PyObject *unused)
{
    return PyLong_FromLongLong(PyInterpreterState_GetID(PyInterpreterState_Get()));
}

/* Releases the GIL from this per-binding image and verifies that its static counters stay
   stable while another binding competes for the C API lock, and that PyGILState_Ensure from
   inside the GIL-released region re-pins cleanly on release. */
static PyObject *
hold_without_gil(PyObject *module, PyObject *args)
{
    int loops = 50;
    int reenter_gil = 0;
    if (!PyArg_ParseTuple(args, "|ip", &loops, &reenter_gil)) {
        return NULL;
    }
    long expected_bss = bss_counter;
    long expected_data = data_counter;
    int ok = 1;
    struct timespec ts;
    ts.tv_sec = 0;
    ts.tv_nsec = 1000000; /* 1 ms */

    Py_BEGIN_ALLOW_THREADS
    for (int i = 0; i < loops; i++) {
        if (*(volatile long *)&bss_counter != expected_bss ||
            *(volatile long *)&data_counter != expected_data) {
            ok = 0;
            break;
        }
        if (reenter_gil && i == loops / 2) {
            PyGILState_STATE gstate = PyGILState_Ensure();
            if (*(volatile long *)&bss_counter != expected_bss ||
                *(volatile long *)&data_counter != expected_data) {
                ok = 0;
            }
            PyGILState_Release(gstate);
        }
        nanosleep(&ts, NULL);
    }
    Py_END_ALLOW_THREADS

    return PyBool_FromLong(ok);
}

/* Bumps the static counters, releases the GIL, notifies `notify_fd` (if >= 0) once detached,
   and reads both counters in a loop for `ms` milliseconds. Returns True iff neither counter
   ever changed while detached. */
static PyObject *
watch_without_gil(PyObject *module, PyObject *args)
{
    int ms = 300;
    int notify_fd = -1;
    if (!PyArg_ParseTuple(args, "|ii", &ms, &notify_fd)) {
        return NULL;
    }
    bss_counter++;
    data_counter += 10;
    long expected_bss = bss_counter;
    long expected_data = data_counter;
    int changed = 0;

    Py_BEGIN_ALLOW_THREADS
    if (notify_fd >= 0) {
        char ready = '1';
        ssize_t ignored = write(notify_fd, &ready, 1);
        (void)ignored;
    }
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (unsigned long iter = 0;; iter++) {
        if (*(volatile long *)&bss_counter != expected_bss ||
            *(volatile long *)&data_counter != expected_data) {
            changed = 1;
            break;
        }
        if ((iter & 1023UL) == 0) {
            clock_gettime(CLOCK_MONOTONIC, &now);
            long long elapsed_ms =
                (long long)(now.tv_sec - start.tv_sec) * 1000LL +
                (long long)(now.tv_nsec - start.tv_nsec) / 1000000LL;
            if (elapsed_ms >= ms) {
                break;
            }
        }
    }
    Py_END_ALLOW_THREADS

    return PyBool_FromLong(!changed);
}

/* Short GIL-released call (~us microseconds) verifying static counters stay intact,
   mirroring a short numpy ufunc/reduction in a tight loop (ADR 0205). */
static PyObject *
short_without_gil(PyObject *module, PyObject *args)
{
    int us = 200;
    if (!PyArg_ParseTuple(args, "|i", &us)) {
        return NULL;
    }
    long expected_bss = bss_counter;
    long expected_data = data_counter;
    int ok = 1;
    struct timespec start, now;

    Py_BEGIN_ALLOW_THREADS
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        if (*(volatile long *)&bss_counter != expected_bss ||
            *(volatile long *)&data_counter != expected_data) {
            ok = 0;
            break;
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        long long elapsed_us =
            (long long)(now.tv_sec - start.tv_sec) * 1000000LL +
            (long long)(now.tv_nsec - start.tv_nsec) / 1000LL;
        if (elapsed_us >= us) {
            break;
        }
    }
    Py_END_ALLOW_THREADS

    return PyBool_FromLong(ok);
}

static PyMethodDef methods[] = {
    {"bump", bump, METH_NOARGS, NULL},
    {"get_cached", get_cached, METH_NOARGS, NULL},
    {"interp_id", interp_id, METH_NOARGS, NULL},
    {"hold_without_gil", hold_without_gil, METH_VARARGS, NULL},
    {"watch_without_gil", watch_without_gil, METH_VARARGS, NULL},
    {"short_without_gil", short_without_gil, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int
exec_module(PyObject *module)
{
    if (module_loaded) {
        PyErr_SetString(PyExc_ImportError, "cannot load module more than once per process");
        return -1;
    }
    module_loaded = 1;

    int64_t id = PyInterpreterState_GetID(PyInterpreterState_Get());
    cached = PyList_New(1);
    if (cached == NULL) {
        return -1;
    }
    PyObject *id_obj = PyLong_FromLongLong(id);
    if (id_obj == NULL) {
        Py_CLEAR(cached);
        return -1;
    }
    PyList_SET_ITEM(cached, 0, id_obj);
    return 0;
}

static int
clear_module(PyObject *module)
{
    Py_CLEAR(cached);
    return 0;
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_subinterp_perbinding",
    .m_size = 0,
    .m_methods = methods,
    .m_slots = slots,
    .m_clear = clear_module,
};

PyMODINIT_FUNC
PyInit_t_subinterp_perbinding(void)
{
    return PyModuleDef_Init(&module_def);
}
