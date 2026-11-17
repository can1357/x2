/* C subclasses of str, bytes and float whose tp_new calls the base type's tp_new and then fills
   a trailing C field (numpy's np.str_/np.bytes_/np.float64 pattern, scalartypes.c.src). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

typedef struct {
    PyUnicodeObject base;
    void *extra;
} StrSub;

typedef struct {
    PyBytesObject base;
    void *extra;
} BytesSub;

typedef struct {
    PyFloatObject base;
    double extra;
} FloatSub;

static PyTypeObject StrSub_Type;
static PyTypeObject Character_Type;
static PyTypeObject BytesDual_Type;
static PyTypeObject StrDual_Type;
static PyTypeObject BytesSub_Type;
static PyTypeObject FloatSub_Type;

static PyObject *
strsub_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    PyObject *self = PyUnicode_Type.tp_new(type, args, kwds);
    if (self == NULL) {
        return NULL;
    }
    ((StrSub *)self)->extra = NULL;
    return self;
}

static PyObject *
bytessub_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    PyObject *self = PyBytes_Type.tp_new(type, args, kwds);
    if (self == NULL) {
        return NULL;
    }
    ((BytesSub *)self)->extra = NULL;
    return self;
}

static PyObject *
floatsub_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    PyObject *self = PyFloat_Type.tp_new(type, args, kwds);
    if (self == NULL) {
        return NULL;
    }
    ((FloatSub *)self)->extra = 2.5;
    return self;
}

static PyObject *
floatsub_extra(PyObject *self, PyObject *unused)
{
    return PyFloat_FromDouble(((FloatSub *)self)->extra);
}

static PyMethodDef floatsub_methods[] = {
    {"extra", floatsub_extra, METH_NOARGS, NULL},
    {NULL},
};

static PyObject *
make_str(PyObject *module, PyObject *arg)
{
    PyObject *args = PyTuple_Pack(1, arg);
    if (args == NULL) {
        return NULL;
    }
    PyObject *result = StrSub_Type.tp_new(&StrSub_Type, args, NULL);
    Py_DECREF(args);
    return result;
}

/* numpy's PyArray_Scalar for NPY_STRING: tp_alloc(type, itemsize), then fill the payload. */
static PyObject *
alloc_bytes(PyObject *module, PyObject *arg)
{
    const char *data;
    Py_ssize_t size;
    if (!PyArg_Parse(arg, "y#", &data, &size)) {
        return NULL;
    }
    PyObject *self = BytesSub_Type.tp_alloc(&BytesSub_Type, size);
    if (self == NULL) {
        return NULL;
    }
    memcpy(PyBytes_AS_STRING(self), data, (size_t)size);
    return self;
}

/* numpy's gentype_alloc: PyObject_Malloc + memset + PyObject_Init(Var). */
static PyObject *
character_alloc(PyTypeObject *type, Py_ssize_t nitems)
{
    const size_t size = _PyObject_VAR_SIZE(type, nitems + 1);
    PyObject *obj = (PyObject *)PyObject_Malloc(size);
    if (obj == NULL) {
        return PyErr_NoMemory();
    }
    memset(obj, 0, size);
    if (type->tp_itemsize == 0) {
        PyObject_Init(obj, type);
    }
    else {
        (void)PyObject_InitVar((PyVarObject *)obj, type, nitems);
    }
    return obj;
}

/* numpy's np.bytes_: tp_base = bytes, tp_bases = (bytes, Character), no tp_alloc of its own;
   PyArray_Scalar(NPY_STRING) allocates with tp_alloc(type, itemsize) and copies the payload
   into PyBytes_AS_STRING. */
static PyObject *
alloc_dual(PyObject *module, PyObject *arg)
{
    const char *data;
    Py_ssize_t size;
    if (!PyArg_Parse(arg, "y#", &data, &size)) {
        return NULL;
    }
    PyObject *self = BytesDual_Type.tp_alloc(&BytesDual_Type, size);
    if (self == NULL) {
        return NULL;
    }
    char *dest = PyBytes_AS_STRING(self);
    if (dest == NULL) {
        Py_DECREF(self);
        PyErr_SetString(PyExc_SystemError, "PyBytes_AS_STRING returned NULL");
        return NULL;
    }
    memcpy(dest, data, (size_t)size);
    return self;
}

/* numpy's np.str_: tp_base = str, tp_bases = (str, Character), a C field after the str struct;
   PyArray_Scalar(NPY_UNICODE) creates it with tp_new, which calls PyUnicode_Type.tp_new. */
typedef struct {
    PyUnicodeObject base;
    Py_UCS4 *obval;
} StrDual;

static PyObject *
strdual_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    PyObject *self = PyUnicode_Type.tp_new(type, args, kwds);
    if (self == NULL) {
        return NULL;
    }
    ((StrDual *)self)->obval = NULL;
    return self;
}

static PyObject *
make_str_dual(PyObject *module, PyObject *arg)
{
    PyObject *args = PyTuple_Pack(1, arg);
    if (args == NULL) {
        return NULL;
    }
    PyObject *result = StrDual_Type.tp_new(&StrDual_Type, args, NULL);
    Py_DECREF(args);
    if (result == NULL) {
        return NULL;
    }
    Py_ssize_t size;
    const char *utf8 = PyUnicode_AsUTF8AndSize(result, &size);
    if (utf8 == NULL) {
        Py_DECREF(result);
        return NULL;
    }
    return Py_BuildValue("(Nny)", result, PyUnicode_GET_LENGTH(result), utf8);
}

static PyMethodDef module_methods[] = {
    {"make_str_dual", make_str_dual, METH_O, "np.str_-style dual-base type: tp_new from C"},
    {"alloc_dual", alloc_dual, METH_O, "np.bytes_-style dual-base type: tp_alloc + payload"},
    {"make_str", make_str, METH_O, "StrSub.tp_new called from C"},
    {"alloc_bytes", alloc_bytes, METH_O, "BytesSub.tp_alloc + PyBytes_AS_STRING writes"},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    StrSub_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    StrSub_Type.tp_name = "t_strsub.StrSub";
    StrSub_Type.tp_basicsize = sizeof(StrSub);
    StrSub_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    StrSub_Type.tp_base = &PyUnicode_Type;
    StrSub_Type.tp_new = strsub_new;
    BytesSub_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    BytesSub_Type.tp_name = "t_strsub.BytesSub";
    BytesSub_Type.tp_basicsize = sizeof(BytesSub);
    BytesSub_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    BytesSub_Type.tp_base = &PyBytes_Type;
    BytesSub_Type.tp_new = bytessub_new;
    FloatSub_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    FloatSub_Type.tp_name = "t_strsub.FloatSub";
    FloatSub_Type.tp_basicsize = sizeof(FloatSub);
    FloatSub_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    FloatSub_Type.tp_base = &PyFloat_Type;
    FloatSub_Type.tp_new = floatsub_new;
    FloatSub_Type.tp_methods = floatsub_methods;
    Character_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    Character_Type.tp_name = "t_strsub.Character";
    Character_Type.tp_basicsize = sizeof(PyObject);
    Character_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    Character_Type.tp_alloc = character_alloc;
    if (PyType_Ready(&Character_Type) < 0) {
        return -1;
    }
    BytesDual_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    BytesDual_Type.tp_name = "t_strsub.BytesDual";
    BytesDual_Type.tp_basicsize = sizeof(PyBytesObject);
    BytesDual_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    BytesDual_Type.tp_base = &PyBytes_Type;
    BytesDual_Type.tp_bases = Py_BuildValue("(OO)", &PyBytes_Type, &Character_Type);
    BytesDual_Type.tp_richcompare = PyBytes_Type.tp_richcompare;
    BytesDual_Type.tp_hash = PyBytes_Type.tp_hash;
    if (BytesDual_Type.tp_bases == NULL || PyType_Ready(&BytesDual_Type) < 0) {
        return -1;
    }
    if (PyModule_AddObjectRef(module, "BytesDual", (PyObject *)&BytesDual_Type) < 0) {
        return -1;
    }
    StrDual_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    StrDual_Type.tp_name = "t_strsub.StrDual";
    StrDual_Type.tp_basicsize = sizeof(StrDual);
    StrDual_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE;
    StrDual_Type.tp_base = &PyUnicode_Type;
    StrDual_Type.tp_bases = Py_BuildValue("(OO)", &PyUnicode_Type, &Character_Type);
    StrDual_Type.tp_new = strdual_new;
    if (StrDual_Type.tp_bases == NULL || PyType_Ready(&StrDual_Type) < 0) {
        return -1;
    }
    if (PyModule_AddObjectRef(module, "StrDual", (PyObject *)&StrDual_Type) < 0) {
        return -1;
    }
    if (PyType_Ready(&StrSub_Type) < 0 || PyType_Ready(&BytesSub_Type) < 0 ||
        PyType_Ready(&FloatSub_Type) < 0) {
        return -1;
    }
    if (PyModule_AddObjectRef(module, "StrSub", (PyObject *)&StrSub_Type) < 0 ||
        PyModule_AddObjectRef(module, "BytesSub", (PyObject *)&BytesSub_Type) < 0 ||
        PyModule_AddObjectRef(module, "FloatSub", (PyObject *)&FloatSub_Type) < 0) {
        return -1;
    }
    return 0;
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, exec_module},
    {0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_strsub", NULL, 0, module_methods, module_slots, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_strsub(void)
{
    return PyModuleDef_Init(&module);
}
