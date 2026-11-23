/* A static type with only the legacy char* attribute slots (tp_getattr / tp_setattr, no
   tp_getattro / tp_setattro), as numpy f2py's PyFortran_Type: attribute reads, writes and
   deletions (tp_setattr with NULL) go through them from Python and from the C API. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

typedef struct {
    PyObject_HEAD
    PyObject *dict;
    long value;
} LegacyObject;

static PyTypeObject Legacy_Type;

static void
legacy_dealloc(PyObject *self)
{
    Py_XDECREF(((LegacyObject *)self)->dict);
    PyObject_Free(self);
}

static PyObject *
legacy_getattr(PyObject *self, char *name)
{
    LegacyObject *o = (LegacyObject *)self;
    PyObject *found = PyDict_GetItemString(o->dict, name);
    if (found != NULL) {
        return Py_NewRef(found);
    }
    if (strcmp(name, "value") == 0) {
        return PyLong_FromLong(o->value);
    }
    if (strcmp(name, "__dict__") == 0) {
        return Py_NewRef(o->dict);
    }
    if (strcmp(name, "boom") == 0) {
        PyErr_SetString(PyExc_KeyError, "boom");
        return NULL;
    }
    return PyErr_Format(PyExc_AttributeError, "legacy has no %s", name);
}

static int
legacy_setattr(PyObject *self, char *name, PyObject *v)
{
    LegacyObject *o = (LegacyObject *)self;
    if (strcmp(name, "value") == 0) {
        if (v == NULL) {
            PyErr_SetString(PyExc_AttributeError, "value cannot be deleted");
            return -1;
        }
        long n = PyLong_AsLong(v);
        if (n == -1 && PyErr_Occurred()) {
            return -1;
        }
        o->value = n;
        return 0;
    }
    if (v == NULL) {
        if (PyDict_DelItemString(o->dict, name) < 0) {
            PyErr_Clear();
            PyErr_Format(PyExc_AttributeError, "cannot delete %s", name);
            return -1;
        }
        return 0;
    }
    if (strcmp(name, "frozen") == 0) {
        PyErr_SetString(PyExc_TypeError, "frozen is read-only");
        return -1;
    }
    return PyDict_SetItemString(o->dict, name, v);
}

static PyObject *
legacy_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    long value = 0;
    if (!PyArg_ParseTuple(args, "|l", &value)) {
        return NULL;
    }
    LegacyObject *o = PyObject_New(LegacyObject, type);
    if (o == NULL) {
        return NULL;
    }
    o->value = value;
    o->dict = PyDict_New();
    if (o->dict == NULL) {
        Py_DECREF(o);
        return NULL;
    }
    return (PyObject *)o;
}

static PyTypeObject Legacy_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_legacyattr.Legacy",
    .tp_basicsize = sizeof(LegacyObject),
    .tp_dealloc = legacy_dealloc,
    .tp_getattr = legacy_getattr,
    .tp_setattr = legacy_setattr,
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_new = legacy_new,
};

/* c_set(obj, name, value): PyObject_SetAttrString; c_del(obj, name): PyObject_DelAttrString;
   c_get(obj, name): PyObject_GetAttrString. */
static PyObject *
c_set(PyObject *module, PyObject *args)
{
    PyObject *obj, *value;
    const char *name;
    if (!PyArg_ParseTuple(args, "OsO", &obj, &name, &value)) {
        return NULL;
    }
    if (PyObject_SetAttrString(obj, name, value) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_del(PyObject *module, PyObject *args)
{
    PyObject *obj;
    const char *name;
    if (!PyArg_ParseTuple(args, "Os", &obj, &name)) {
        return NULL;
    }
    if (PyObject_DelAttrString(obj, name) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_get(PyObject *module, PyObject *args)
{
    PyObject *obj;
    const char *name;
    if (!PyArg_ParseTuple(args, "Os", &obj, &name)) {
        return NULL;
    }
    return PyObject_GetAttrString(obj, name);
}

static PyMethodDef methods[] = {
    {"c_set", c_set, METH_VARARGS, NULL},
    {"c_del", c_del, METH_VARARGS, NULL},
    {"c_get", c_get, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef moduledef = {
    PyModuleDef_HEAD_INIT, "t_legacyattr", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_legacyattr(void)
{
    PyObject *module = PyModule_Create(&moduledef);
    if (module == NULL) {
        return NULL;
    }
    if (PyType_Ready(&Legacy_Type) < 0 || PyModule_AddType(module, &Legacy_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
