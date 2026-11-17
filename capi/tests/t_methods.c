/* Functions of every METH_* calling convention, module-level and in a type (METH_METHOD,
   METH_CLASS, METH_STATIC, METH_COEXIST), and the argument-count errors the runtime raises. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
describe(const char *kind, PyObject *self, PyObject *args, PyObject *kwargs)
{
    return Py_BuildValue("(sOOO)", kind, self ? self : Py_None, args ? args : Py_None,
                         kwargs ? kwargs : Py_None);
}

static PyObject *
f_noargs(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return describe("noargs", NULL, NULL, NULL);
}

static PyObject *
f_o(PyObject *self, PyObject *arg)
{
    return describe("o", NULL, arg, NULL);
}

static PyObject *
f_varargs(PyObject *self, PyObject *args)
{
    return describe("varargs", NULL, args, NULL);
}

static PyObject *
f_varargs_kw(PyObject *self, PyObject *args, PyObject *kwargs)
{
    return describe("varargs_kw", NULL, args, kwargs);
}

static PyObject *
build_vector(PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    Py_ssize_t nkw = kwnames ? PyTuple_GET_SIZE(kwnames) : 0;
    PyObject *positional = PyTuple_New(nargs);
    if (positional == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nargs; i++) {
        PyTuple_SET_ITEM(positional, i, Py_NewRef(args[i]));
    }
    PyObject *keywords = PyList_New(0);
    if (keywords == NULL) {
        Py_DECREF(positional);
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nkw; i++) {
        PyObject *pair = PyTuple_Pack(2, PyTuple_GET_ITEM(kwnames, i), args[nargs + i]);
        if (pair == NULL || PyList_Append(keywords, pair) < 0) {
            Py_XDECREF(pair);
            Py_DECREF(positional);
            Py_DECREF(keywords);
            return NULL;
        }
        Py_DECREF(pair);
    }
    PyObject *result = PyTuple_Pack(2, positional, keywords);
    Py_DECREF(positional);
    Py_DECREF(keywords);
    return result;
}

static PyObject *
f_fastcall(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    PyObject *vector = build_vector(args, nargs, NULL);
    if (vector == NULL) {
        return NULL;
    }
    PyObject *result = describe("fastcall", NULL, vector, NULL);
    Py_DECREF(vector);
    return result;
}

static PyObject *
f_fastcall_kw(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    PyObject *vector = build_vector(args, nargs, kwnames);
    if (vector == NULL) {
        return NULL;
    }
    PyObject *result = describe("fastcall_kw", NULL, vector, NULL);
    Py_DECREF(vector);
    return result;
}

static PyObject *
f_self_is_module(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyBool_FromLong(PyModule_Check(self));
}

/* ---- a type with METH_METHOD, METH_CLASS, METH_STATIC and METH_COEXIST ---- */

typedef struct {
    PyObject_HEAD
    long tag;
} WidgetObject;

static PyObject *
widget_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    long tag = 0;
    static char *kwlist[] = {"tag", NULL};
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|l:Widget", kwlist, &tag)) {
        return NULL;
    }
    WidgetObject *self = (WidgetObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->tag = tag;
    }
    return (PyObject *)self;
}

static PyObject *
widget_method(PyObject *self, PyTypeObject *defining_class, PyObject *const *args,
              Py_ssize_t nargs, PyObject *kwnames)
{
    PyObject *vector = build_vector(args, nargs, kwnames);
    if (vector == NULL) {
        return NULL;
    }
    PyObject *result = Py_BuildValue("(slsN)", "method", ((WidgetObject *)self)->tag,
                                     defining_class->tp_name, vector);
    return result;
}

static PyObject *
widget_classmethod(PyObject *cls, PyObject *args)
{
    return Py_BuildValue("(ssO)", "class", ((PyTypeObject *)cls)->tp_name, args);
}

static PyObject *
widget_staticmethod(PyObject *self, PyObject *args)
{
    return Py_BuildValue("(sOO)", "static", self ? self : Py_None, args);
}

static PyObject *
widget_noargs(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((WidgetObject *)self)->tag);
}

static Py_ssize_t
widget_length(PyObject *self)
{
    return 7;
}

static PyObject *
widget_len_coexist(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyUnicode_FromString("coexisting __len__");
}

static PyMethodDef widget_methods[] = {
    {"method", (PyCFunction)(void (*)(void))widget_method,
     METH_METHOD | METH_FASTCALL | METH_KEYWORDS, "METH_METHOD"},
    {"cm", widget_classmethod, METH_VARARGS | METH_CLASS, "METH_CLASS"},
    {"sm", widget_staticmethod, METH_VARARGS | METH_STATIC, "METH_STATIC"},
    {"tag", widget_noargs, METH_NOARGS, "tag value"},
    {"__len__", widget_len_coexist, METH_NOARGS | METH_COEXIST, "coexist"},
    {NULL}
};

static PySequenceMethods widget_as_sequence = {
    .sq_length = widget_length,
};

static PyTypeObject Widget_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_methods.Widget",
    .tp_basicsize = sizeof(WidgetObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = widget_new,
    .tp_methods = widget_methods,
    .tp_as_sequence = &widget_as_sequence,
    .tp_doc = "A widget.",
};

static PyMethodDef module_methods[] = {
    {"noargs", f_noargs, METH_NOARGS, "noargs() -> tuple"},
    {"o", f_o, METH_O, "o(x) -> tuple"},
    {"varargs", f_varargs, METH_VARARGS, NULL},
    {"varargs_kw", (PyCFunction)(void (*)(void))f_varargs_kw, METH_VARARGS | METH_KEYWORDS, NULL},
    {"fastcall", (PyCFunction)(void (*)(void))f_fastcall, METH_FASTCALL, NULL},
    {"fastcall_kw", (PyCFunction)(void (*)(void))f_fastcall_kw, METH_FASTCALL | METH_KEYWORDS, NULL},
    {"self_is_module", f_self_is_module, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_methods",
    .m_doc = "METH_* conventions",
    .m_size = -1,
    .m_methods = module_methods,
};

PyMODINIT_FUNC
PyInit_t_methods(void)
{
    if (PyType_Ready(&Widget_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Widget", (PyObject *)&Widget_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
