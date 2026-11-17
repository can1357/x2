/* C-held references as collector roots (docs/contracts/capi.md §10.3): a pointer C obtained
   borrowed (or kept after releasing it) and then took with an inline Py_INCREF must keep its
   object alive once every other reference is gone, whether the object was young or old when
   C took it, across minor (gc.collect(0)) and major (gc.collect()) collections. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* The container of the "old" case, kept across collections by prepare_old. */
static PyObject *old_list = NULL;
/* A pointer into old_list that C released (count back to what the list holds). */
static PyObject *old_released = NULL;

static int
collect(int generation)
{
    PyObject *gc = PyImport_ImportModule("gc");
    if (gc == NULL) {
        return -1;
    }
    PyObject *result = generation < 0 ? PyObject_CallMethod(gc, "collect", NULL)
                                      : PyObject_CallMethod(gc, "collect", "i", generation);
    Py_DECREF(gc);
    if (result == NULL) {
        return -1;
    }
    Py_DECREF(result);
    return 0;
}

static int
collect_all(void)
{
    if (collect(0) < 0 || collect(-1) < 0 || collect(0) < 0 || collect(-1) < 0) {
        return -1;
    }
    return 0;
}

/* A fresh list holding a fresh str and a fresh list; the items are young. */
static PyObject *
fresh_container(const char *tag)
{
    PyObject *list = PyList_New(0);
    PyObject *text = PyUnicode_FromFormat("%s-text", tag);
    PyObject *inner = Py_BuildValue("[si]", tag, 42);
    if (list == NULL || text == NULL || inner == NULL || PyList_Append(list, text) < 0 ||
        PyList_Append(list, inner) < 0) {
        Py_XDECREF(list);
        Py_XDECREF(text);
        Py_XDECREF(inner);
        return NULL;
    }
    Py_DECREF(text);
    Py_DECREF(inner);
    return list;
}

/* Young objects: borrowed from a container, inline-increfed, container dropped, collected. */
static PyObject *
young_borrowed(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *list = fresh_container("young");
    if (list == NULL) {
        return NULL;
    }
    PyObject *text = PyList_GetItem(list, 0);
    PyObject *inner = PyList_GET_ITEM(list, 1);
    if (text == NULL) {
        Py_DECREF(list);
        return NULL;
    }
    Py_INCREF(text);
    Py_INCREF(inner);
    Py_DECREF(list);
    if (collect_all() < 0) {
        Py_DECREF(text);
        Py_DECREF(inner);
        return NULL;
    }
    PyObject *result = PyTuple_Pack(2, text, inner);
    Py_DECREF(text);
    Py_DECREF(inner);
    return result;
}

/* Young object kept after C released it (count 0 for C), then taken back inline. */
static PyObject *
young_released(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *list = PyList_New(0);
    PyObject *text = PyUnicode_FromFormat("released-%d", 5);
    if (list == NULL || text == NULL || PyList_Append(list, text) < 0) {
        Py_XDECREF(list);
        Py_XDECREF(text);
        return NULL;
    }
    Py_DECREF(text);   /* only the list holds it now; C keeps the pointer */
    Py_INCREF(text);   /* inline: C holds it again */
    Py_DECREF(list);
    if (collect_all() < 0) {
        Py_DECREF(text);
        return NULL;
    }
    return text;
}

/* Builds the container of the old case and keeps it; the caller collects so its items age. */
static PyObject *
prepare_old(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    Py_CLEAR(old_list);
    old_list = fresh_container("old");
    if (old_list == NULL) {
        return NULL;
    }
    PyObject *text = PyUnicode_FromFormat("old-released-%d", 9);
    if (text == NULL || PyList_Append(old_list, text) < 0) {
        Py_XDECREF(text);
        return NULL;
    }
    old_released = text;
    Py_DECREF(text);   /* only the list holds it; C keeps the pointer */
    Py_RETURN_NONE;
}

/* Old objects (survived collections): borrowed or kept after release, inline-increfed, then
   the container is dropped and collected. */
static PyObject *
old_inline(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    if (old_list == NULL || old_released == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "prepare_old first");
        return NULL;
    }
    PyObject *text = PyList_GetItem(old_list, 0);
    PyObject *inner = PyList_GET_ITEM(old_list, 1);
    PyObject *released = old_released;
    if (text == NULL) {
        return NULL;
    }
    Py_INCREF(text);
    Py_INCREF(inner);
    Py_INCREF(released);
    old_released = NULL;
    Py_CLEAR(old_list);
    if (collect_all() < 0) {
        Py_DECREF(text);
        Py_DECREF(inner);
        Py_DECREF(released);
        return NULL;
    }
    PyObject *result = PyTuple_Pack(3, text, inner, released);
    Py_DECREF(text);
    Py_DECREF(inner);
    Py_DECREF(released);
    return result;
}

static PyMethodDef methods[] = {
    {"young_borrowed", young_borrowed, METH_NOARGS, NULL},
    {"young_released", young_released, METH_NOARGS, NULL},
    {"prepare_old", prepare_old, METH_NOARGS, NULL},
    {"old_inline", old_inline, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_roots", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_roots(void)
{
    return PyModule_Create(&module_def);
}
