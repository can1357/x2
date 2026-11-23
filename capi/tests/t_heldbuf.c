/* Buffers C holds across Python code: PyObject_GetBuffer views of Python exporters kept in C
 * memory, released later, in any order and from any thread holding the GIL. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

#define SLOTS 8

static Py_buffer views[SLOTS];
static int used[SLOTS];

/* get(obj, writable) -> slot number */
static PyObject *
get(PyObject *self, PyObject *args)
{
    PyObject *obj;
    int writable;
    if (!PyArg_ParseTuple(args, "Op", &obj, &writable)) {
        return NULL;
    }
    for (int slot = 0; slot < SLOTS; slot++) {
        if (!used[slot]) {
            int flags = PyBUF_FULL_RO | (writable ? PyBUF_WRITABLE : 0);
            if (PyObject_GetBuffer(obj, &views[slot], flags) < 0) {
                return NULL;
            }
            used[slot] = 1;
            return PyLong_FromLong(slot);
        }
    }
    PyErr_SetString(PyExc_RuntimeError, "no free slot");
    return NULL;
}

static Py_buffer *
view_of(PyObject *arg)
{
    long slot = PyLong_AsLong(arg);
    if (slot == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (slot < 0 || slot >= SLOTS || !used[slot]) {
        PyErr_SetString(PyExc_ValueError, "no such view");
        return NULL;
    }
    return &views[slot];
}

/* read(slot) -> bytes of the view */
static PyObject *
read_view(PyObject *self, PyObject *arg)
{
    Py_buffer *view = view_of(arg);
    if (view == NULL) {
        return NULL;
    }
    return PyBytes_FromStringAndSize(view->buf, view->len);
}

/* poke(slot, byte): writes the first byte */
static PyObject *
poke(PyObject *self, PyObject *args)
{
    PyObject *slot;
    int byte;
    if (!PyArg_ParseTuple(args, "Oi", &slot, &byte)) {
        return NULL;
    }
    Py_buffer *view = view_of(slot);
    if (view == NULL) {
        return NULL;
    }
    if (view->readonly || view->len == 0) {
        PyErr_SetString(PyExc_ValueError, "not writable");
        return NULL;
    }
    ((char *)view->buf)[0] = (char)byte;
    Py_RETURN_NONE;
}

/* describe(slot) -> (len, readonly, format, ndim, itemsize, type of obj) */
static PyObject *
describe(PyObject *self, PyObject *arg)
{
    Py_buffer *view = view_of(arg);
    if (view == NULL) {
        return NULL;
    }
    return Py_BuildValue("(nisniO)", view->len, view->readonly,
                         view->format ? view->format : "", (Py_ssize_t)view->ndim,
                         (int)view->itemsize, (PyObject *)Py_TYPE(view->obj));
}

/* release(slot) */
static PyObject *
release_view(PyObject *self, PyObject *arg)
{
    Py_buffer *view = view_of(arg);
    if (view == NULL) {
        return NULL;
    }
    PyBuffer_Release(view);
    used[view - views] = 0;
    Py_RETURN_NONE;
}

/* Borrow an item without returning it or acquiring a reference. */
static PyObject *
borrow_first(PyObject *self, PyObject *owner)
{
    PyObject *item;
    if (PyList_Check(owner)) {
        item = PyList_GetItem(owner, 0);
    }
    else {
        PyObject *key = PyLong_FromLong(0);
        if (key == NULL) {
            return NULL;
        }
        item = PyDict_GetItem(owner, key);
        Py_DECREF(key);
    }
    if (item == NULL && PyErr_Occurred()) {
        return NULL;
    }
    return PyBool_FromLong(item != NULL);
}

static PyMethodDef methods[] = {
    {"get", get, METH_VARARGS, NULL},
    {"read", read_view, METH_O, NULL},
    {"poke", poke, METH_VARARGS, NULL},
    {"describe", describe, METH_O, NULL},
    {"release", release_view, METH_O, NULL},
    {"borrow_first", borrow_first, METH_O, NULL},
    {NULL},
};

static PyModuleDef_Slot slots[] = {
    {Py_mod_multiple_interpreters, Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_heldbuf", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_t_heldbuf(void)
{
    return PyModuleDef_Init(&module);
}
