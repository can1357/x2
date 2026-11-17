/* Borrowed references and stored-then-released pointers that CPython code relies on staying
   valid: items of containers the caller keeps alive, values stored into a container and then
   released, PyErr_Occurred's type, and objects kept only in a C static across collections. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *kept = NULL;

static PyObject *
collect(void)
{
    PyObject *gc = PyImport_ImportModule("gc");
    if (gc == NULL) {
        return NULL;
    }
    PyObject *result = PyObject_CallMethod(gc, "collect", NULL);
    Py_DECREF(gc);
    return result;
}

static PyObject *
store_then_release(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    /* PyDict_SetItem(d, k, v); Py_DECREF(v); use(v): v lives on through d. */
    PyObject *d = PyDict_New();
    PyObject *l = PyList_New(0);
    if (d == NULL || l == NULL) {
        Py_XDECREF(d);
        Py_XDECREF(l);
        return NULL;
    }
    PyObject *values[4];
    values[0] = PyFloat_FromDouble(1.5);
    values[1] = PyLong_FromLong(1L << 50);
    values[2] = PyUnicode_FromFormat("text-%d", 3);
    values[3] = Py_BuildValue("(ii)", 1, 2);
    for (int i = 0; i < 4; i++) {
        if (values[i] == NULL) {
            Py_DECREF(d);
            Py_DECREF(l);
            return NULL;
        }
        PyObject *key = PyLong_FromLong(i);
        if (key == NULL || PyDict_SetItem(d, key, values[i]) < 0 ||
            PyList_Append(l, values[i]) < 0) {
            Py_XDECREF(key);
            Py_DECREF(d);
            Py_DECREF(l);
            return NULL;
        }
        Py_DECREF(key);
        Py_DECREF(values[i]);
    }
    PyObject *collected = collect();
    if (collected == NULL) {
        Py_DECREF(d);
        Py_DECREF(l);
        return NULL;
    }
    Py_DECREF(collected);
    /* values[] are borrowed from d and l now. */
    PyObject *result = Py_BuildValue("(dOOO)", PyFloat_AsDouble(values[0]), values[1], values[2],
                                     values[3]);
    Py_DECREF(d);
    Py_DECREF(l);
    return result;
}

static PyObject *
borrowed_items(PyObject *module, PyObject *args)
{
    PyObject *seq, *mapping;
    if (!PyArg_ParseTuple(args, "OO", &seq, &mapping)) {
        return NULL;
    }
    PyObject *first = PyList_GetItem(seq, 0);
    PyObject *last = PyList_GET_ITEM(seq, PyList_GET_SIZE(seq) - 1);
    PyObject *value = PyDict_GetItemString(mapping, "key");
    PyObject *tuple_item = PyTuple_GetItem(PyList_GET_ITEM(seq, 1), 0);
    if (first == NULL || tuple_item == NULL) {
        return NULL;
    }
    PyObject *collected = collect();
    if (collected == NULL) {
        return NULL;
    }
    Py_DECREF(collected);
    return Py_BuildValue("(OOOO)", first, last, value ? value : Py_None, tuple_item);
}

static PyObject *
iterate_fast(PyObject *module, PyObject *iterable)
{
    PyObject *fast = PySequence_Fast(iterable, "need an iterable");
    if (fast == NULL) {
        return NULL;
    }
    Py_ssize_t n = PySequence_Fast_GET_SIZE(fast);
    PyObject **items = PySequence_Fast_ITEMS(fast);
    PyObject *out = PyList_New(n);
    if (out == NULL) {
        Py_DECREF(fast);
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyList_SET_ITEM(out, n - 1 - i, Py_NewRef(items[i]));
    }
    Py_DECREF(fast);
    return out;
}

static PyObject *
keep(PyObject *module, PyObject *obj)
{
    Py_XSETREF(kept, Py_NewRef(obj));
    Py_RETURN_NONE;
}

static PyObject *
get_kept(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    if (kept == NULL) {
        Py_RETURN_NONE;
    }
    return Py_NewRef(kept);
}

static PyObject *
occurred_type(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyErr_SetString(PyExc_IndexError, "probe");
    PyObject *type = PyErr_Occurred();
    PyObject *collected = collect();
    Py_XDECREF(collected);
    int is_index = type == PyExc_IndexError;
    PyErr_Clear();
    return PyBool_FromLong(is_index);
}

static PyObject *
build_tuple_inplace(PyObject *module, PyObject *arg)
{
    Py_ssize_t n = PyLong_AsSsize_t(arg);
    if (n < 0) {
        return NULL;
    }
    PyObject *t = PyTuple_New(n);
    if (t == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *item = PyFloat_FromDouble((double)i / 4);
        if (item == NULL) {
            Py_DECREF(t);
            return NULL;
        }
        PyTuple_SET_ITEM(t, i, item);
    }
    PyObject *collected = collect();
    Py_XDECREF(collected);
    double total = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        total += PyFloat_AS_DOUBLE(PyTuple_GET_ITEM(t, i));
    }
    return Py_BuildValue("(Nd)", t, total);
}

static PyMethodDef methods[] = {
    {"store_then_release", store_then_release, METH_NOARGS, NULL},
    {"borrowed_items", borrowed_items, METH_VARARGS, NULL},
    {"iterate_fast", iterate_fast, METH_O, NULL},
    {"keep", keep, METH_O, NULL},
    {"get_kept", get_kept, METH_NOARGS, NULL},
    {"occurred_type", occurred_type, METH_NOARGS, NULL},
    {"build_tuple_inplace", build_tuple_inplace, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_borrowed", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_borrowed(void)
{
    return PyModule_Create(&module_def);
}
