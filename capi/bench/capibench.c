/* Micro-benchmarks of the C API's per-object costs (capi/tools/capibench.py).
 *
 * Python-side loops measure calls into C (METH_NOARGS / METH_O / METH_FASTCALL, member and
 * getset descriptors, tp_getattro, object creation and destruction); C-side loops (the
 * `loop_*` functions, N iterations each) measure single C API calls without the call into C. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

/* ---- functions called from Python ---------------------------------------------------- */

static PyObject *
noargs(PyObject *self, PyObject *unused)
{
    Py_RETURN_NONE;
}

static PyObject *
one(PyObject *self, PyObject *arg)
{
    return Py_NewRef(arg);
}

static PyObject *
fast(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    return Py_NewRef(nargs > 0 ? args[0] : Py_None);
}

static PyObject *
fastkw(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    return Py_NewRef(nargs > 0 ? args[0] : Py_None);
}

static PyObject *
varargs(PyObject *self, PyObject *args)
{
    PyObject *first = Py_None;
    if (!PyArg_ParseTuple(args, "|O", &first)) {
        return NULL;
    }
    return Py_NewRef(first);
}

/* ---- C-side loops: (object..., n) ---------------------------------------------------- */

static int
count_of(PyObject *arg, Py_ssize_t *n)
{
    *n = PyLong_AsSsize_t(arg);
    return *n == -1 && PyErr_Occurred() ? -1 : 0;
}

static PyObject *
loop_call(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *result = PyObject_CallNoArgs(args[0]);
        if (result == NULL) {
            return NULL;
        }
        Py_DECREF(result);
    }
    Py_RETURN_NONE;
}

static PyObject *
loop_call_one(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 3 || count_of(args[2], &n) < 0) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *result = PyObject_CallOneArg(args[0], args[1]);
        if (result == NULL) {
            return NULL;
        }
        Py_DECREF(result);
    }
    Py_RETURN_NONE;
}

static PyObject *
loop_incref(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    PyObject *volatile obj = args[0];
    for (Py_ssize_t i = 0; i < n; i++) {
        Py_INCREF(obj);
        Py_DECREF(obj);
    }
    Py_RETURN_NONE;
}

static PyObject *
loop_as_long(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    long total = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        total += PyLong_AsLong(args[0]);
    }
    if (PyErr_Occurred()) {
        return NULL;
    }
    return PyLong_FromLong(total);
}

static PyObject *
loop_from_long(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 1 || count_of(args[0], &n) < 0) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *value = PyLong_FromLong(1000 + (long)(i & 1023));
        if (value == NULL) {
            return NULL;
        }
        Py_DECREF(value);
    }
    Py_RETURN_NONE;
}

static PyObject *
loop_as_double(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    double total = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        total += PyFloat_AsDouble(args[0]);
    }
    if (PyErr_Occurred()) {
        return NULL;
    }
    return PyFloat_FromDouble(total);
}

static PyObject *
loop_as_utf8(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    Py_ssize_t total = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        Py_ssize_t size;
        const char *text = PyUnicode_AsUTF8AndSize(args[0], &size);
        if (text == NULL) {
            return NULL;
        }
        total += size + text[0];
    }
    return PyLong_FromSsize_t(total);
}

static PyObject *
loop_list_get(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || !PyList_Check(args[0]) || count_of(args[1], &n) < 0) {
        return NULL;
    }
    Py_ssize_t size = PyList_GET_SIZE(args[0]);
    Py_ssize_t hits = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        hits += PyList_GET_ITEM(args[0], i % size) == Py_None;
    }
    return PyLong_FromSsize_t(hits);
}

static PyObject *
loop_tuple_get(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || !PyTuple_Check(args[0]) || count_of(args[1], &n) < 0) {
        return NULL;
    }
    Py_ssize_t size = PyTuple_GET_SIZE(args[0]);
    Py_ssize_t hits = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        hits += PyTuple_GET_ITEM(args[0], i % size) == Py_None;
    }
    return PyLong_FromSsize_t(hits);
}

static PyObject *
loop_dict_get(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 3 || !PyDict_Check(args[0]) || count_of(args[2], &n) < 0) {
        return NULL;
    }
    Py_ssize_t hits = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        hits += PyDict_GetItemWithError(args[0], args[1]) != NULL;
    }
    if (PyErr_Occurred()) {
        return NULL;
    }
    return PyLong_FromSsize_t(hits);
}

static PyObject *
loop_buffer(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 2 || count_of(args[1], &n) < 0) {
        return NULL;
    }
    Py_ssize_t total = 0;
    for (Py_ssize_t i = 0; i < n; i++) {
        Py_buffer view;
        if (PyObject_GetBuffer(args[0], &view, PyBUF_SIMPLE) < 0) {
            return NULL;
        }
        total += view.len;
        PyBuffer_Release(&view);
    }
    return PyLong_FromSsize_t(total);
}

static PyObject *
loop_getattr(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    Py_ssize_t n;
    if (nargs != 3 || count_of(args[2], &n) < 0) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *value = PyObject_GetAttr(args[0], args[1]);
        if (value == NULL) {
            return NULL;
        }
        Py_DECREF(value);
    }
    Py_RETURN_NONE;
}

/* ---- C types ------------------------------------------------------------------------- */

typedef struct {
    PyObject_HEAD
    Py_ssize_t value;
    PyObject *ref;
} Obj;

static int
obj_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(((Obj *)op)->ref);
    Py_VISIT(Py_TYPE(op));
    return 0;
}

static int
obj_clear(PyObject *op)
{
    Py_CLEAR(((Obj *)op)->ref);
    return 0;
}

static void
plain_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    Py_XDECREF(((Obj *)op)->ref);
    tp->tp_free(op);
    Py_DECREF(tp);
}

static void
gc_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    (void)obj_clear(op);
    tp->tp_free(op);
    Py_DECREF(tp);
}

static PyObject *
obj_get(PyObject *op, void *closure)
{
    return PyLong_FromSsize_t(((Obj *)op)->value);
}

static int
obj_set(PyObject *op, PyObject *value, void *closure)
{
    Py_ssize_t v = PyLong_AsSsize_t(value);
    if (v == -1 && PyErr_Occurred()) {
        return -1;
    }
    ((Obj *)op)->value = v;
    return 0;
}

static PyObject *
obj_method(PyObject *op, PyObject *unused)
{
    Py_RETURN_NONE;
}

static PyObject *
obj_getattro(PyObject *op, PyObject *name)
{
    if (PyUnicode_Check(name) && PyUnicode_CompareWithASCIIString(name, "dyn") == 0) {
        return PyLong_FromSsize_t(((Obj *)op)->value);
    }
    return PyObject_GenericGetAttr(op, name);
}

static PyMemberDef obj_members[] = {
    {"member", Py_T_PYSSIZET, offsetof(Obj, value), 0, NULL},
    {"ref", Py_T_OBJECT_EX, offsetof(Obj, ref), 0, NULL},
    {NULL},
};

static PyGetSetDef obj_getsets[] = {
    {"prop", obj_get, obj_set, NULL, NULL},
    {NULL},
};

static PyMethodDef obj_methods[] = {
    {"method", obj_method, METH_NOARGS, NULL},
    {NULL},
};

static PyType_Slot plain_slots[] = {
    {Py_tp_dealloc, plain_dealloc},
    {Py_tp_members, obj_members},
    {Py_tp_getset, obj_getsets},
    {Py_tp_methods, obj_methods},
    {Py_tp_getattro, obj_getattro},
    {0, NULL},
};

static PyType_Spec plain_spec = {
    "capibench.Plain", sizeof(Obj), 0, Py_TPFLAGS_DEFAULT, plain_slots,
};

static PyType_Slot gc_slots[] = {
    {Py_tp_dealloc, gc_dealloc},
    {Py_tp_traverse, obj_traverse},
    {Py_tp_clear, obj_clear},
    {Py_tp_members, obj_members},
    {Py_tp_getset, obj_getsets},
    {Py_tp_methods, obj_methods},
    {0, NULL},
};

static PyType_Spec gc_spec = {
    "capibench.Gc", sizeof(Obj), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC, gc_slots,
};

/* Isolate the default C getter and operator-slot bridge from the extension's work. */
static PyObject *
obj_add(PyObject *left, PyObject *right)
{
    return Py_NewRef(left);
}

static PyObject *
obj_negative(PyObject *op)
{
    return Py_NewRef(op);
}

static PyObject *
obj_richcompare(PyObject *left, PyObject *right, int op)
{
    if (op == Py_EQ) {
        return PyBool_FromLong(left == right);
    }
    Py_RETURN_NOTIMPLEMENTED;
}

static PyType_Slot generic_slots[] = {
    {Py_tp_dealloc, plain_dealloc},
    {Py_tp_methods, obj_methods},
    {Py_tp_getattro, PyObject_GenericGetAttr},
    {Py_nb_add, obj_add},
    {Py_nb_negative, obj_negative},
    {Py_tp_richcompare, obj_richcompare},
    {0, NULL},
};

static PyType_Spec generic_spec = {
    "capibench.Generic", sizeof(Obj), 0, Py_TPFLAGS_DEFAULT, generic_slots,
};

/* ---- module -------------------------------------------------------------------------- */

static PyMethodDef methods[] = {
    {"noargs", noargs, METH_NOARGS, NULL},
    {"one", one, METH_O, NULL},
    {"fast", _PyCFunction_CAST(fast), METH_FASTCALL, NULL},
    {"fastkw", _PyCFunction_CAST(fastkw), METH_FASTCALL | METH_KEYWORDS, NULL},
    {"varargs", varargs, METH_VARARGS, NULL},
    {"loop_call", _PyCFunction_CAST(loop_call), METH_FASTCALL, NULL},
    {"loop_call_one", _PyCFunction_CAST(loop_call_one), METH_FASTCALL, NULL},
    {"loop_incref", _PyCFunction_CAST(loop_incref), METH_FASTCALL, NULL},
    {"loop_as_long", _PyCFunction_CAST(loop_as_long), METH_FASTCALL, NULL},
    {"loop_from_long", _PyCFunction_CAST(loop_from_long), METH_FASTCALL, NULL},
    {"loop_as_double", _PyCFunction_CAST(loop_as_double), METH_FASTCALL, NULL},
    {"loop_as_utf8", _PyCFunction_CAST(loop_as_utf8), METH_FASTCALL, NULL},
    {"loop_list_get", _PyCFunction_CAST(loop_list_get), METH_FASTCALL, NULL},
    {"loop_tuple_get", _PyCFunction_CAST(loop_tuple_get), METH_FASTCALL, NULL},
    {"loop_dict_get", _PyCFunction_CAST(loop_dict_get), METH_FASTCALL, NULL},
    {"loop_buffer", _PyCFunction_CAST(loop_buffer), METH_FASTCALL, NULL},
    {"loop_getattr", _PyCFunction_CAST(loop_getattr), METH_FASTCALL, NULL},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    PyObject *plain = PyType_FromModuleAndSpec(module, &plain_spec, NULL);
    if (PyModule_Add(module, "Plain", plain) < 0) {
        return -1;
    }
    PyObject *gc = PyType_FromModuleAndSpec(module, &gc_spec, NULL);
    if (PyModule_Add(module, "Gc", gc) < 0) {
        return -1;
    }
    PyObject *generic = PyType_FromModuleAndSpec(module, &generic_spec, NULL);
    return PyModule_Add(module, "Generic", generic);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "capibench", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_capibench(void)
{
    return PyModuleDef_Init(&module_def);
}
