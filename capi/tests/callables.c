/* W5 callables: PyMethodDef conventions on module functions and type methods, argument and
   result errors (_Py_CheckFunctionResult), PyCFunction/PyCMethod constructors and accessors,
   calling Python from C (PyObject_Call*, vectorcall), method/static/class/instance method
   objects, PyDictProxy_New and the PyFunction_Get* helpers. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
pack_vector(const char *kind, PyObject *self, PyObject *const *args, Py_ssize_t nargs,
            PyObject *kwnames)
{
    PyObject *positional = PyTuple_New(nargs);
    if (positional == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nargs; i++) {
        PyTuple_SET_ITEM(positional, i, Py_NewRef(args[i]));
    }
    PyObject *names = kwnames ? Py_NewRef(kwnames) : Py_NewRef(Py_None);
    PyObject *values;
    Py_ssize_t nkw = kwnames ? PyTuple_GET_SIZE(kwnames) : 0;
    values = PyTuple_New(nkw);
    if (values == NULL) {
        Py_DECREF(positional);
        Py_DECREF(names);
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nkw; i++) {
        PyTuple_SET_ITEM(values, i, Py_NewRef(args[nargs + i]));
    }
    return Py_BuildValue("(sONNN)", kind, self ? self : Py_None, positional, names, values);
}

/* ---- module functions ---- */

static PyObject *
f_noargs(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return Py_BuildValue("(sO)", "noargs", self == NULL ? Py_None : Py_True);
}

static PyObject *
f_o(PyObject *self, PyObject *arg)
{
    return Py_BuildValue("(sO)", "o", arg);
}

static PyObject *
f_varargs(PyObject *self, PyObject *args)
{
    return Py_BuildValue("(sO)", "varargs", args);
}

static PyObject *
f_varargs_kw(PyObject *self, PyObject *args, PyObject *kwargs)
{
    return Py_BuildValue("(sOO)", "varargs_kw", args, kwargs ? kwargs : Py_None);
}

static PyObject *
f_fast(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    return pack_vector("fast", NULL, args, nargs, NULL);
}

static PyObject *
f_fast_kw(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    return pack_vector("fast_kw", NULL, args, nargs, kwnames);
}

static PyObject *
f_null(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return NULL;
}

static PyObject *
f_result_and_error(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyErr_SetString(PyExc_ValueError, "pending");
    return Py_NewRef(Py_None);
}

static PyObject *
f_raise(PyObject *self, PyObject *arg)
{
    PyErr_SetObject(PyExc_KeyError, arg);
    return NULL;
}

/* ---- PyCFunction constructors and accessors ---- */

static PyMethodDef bad_flags_def = {"bad", (PyCFunction)f_noargs, METH_NOARGS | METH_O, NULL};
static PyMethodDef plain_def = {"plain", (PyCFunction)f_noargs, METH_NOARGS, "plain()\n--\n\nA plain function."};
static PyMethodDef method_def_no_flag = {"nomethod", (PyCFunction)(void (*)(void))f_fast_kw,
                                         METH_FASTCALL | METH_KEYWORDS, NULL};
static PyObject *
m_defining(PyObject *self, PyTypeObject *cls, PyObject *const *args, Py_ssize_t nargs,
           PyObject *kwnames)
{
    return Py_BuildValue("(sOn)", "defining", (PyObject *)cls, nargs);
}
static PyMethodDef method_def_flag = {"withmethod", (PyCFunction)(void (*)(void))m_defining,
                                      METH_METHOD | METH_FASTCALL | METH_KEYWORDS, NULL};

static PyObject *
c_new_bad_flags(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyCFunction_New(&bad_flags_def, NULL);
}

static PyObject *
c_new_plain(PyObject *self, PyObject *arg)
{
    return PyCFunction_NewEx(&plain_def, arg == Py_None ? NULL : arg, NULL);
}

static PyObject *
c_cmethod_no_flag(PyObject *self, PyObject *cls)
{
    return PyCMethod_New(&method_def_no_flag, NULL, NULL, (PyTypeObject *)cls);
}

static PyObject *
c_cmethod_no_class(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyCMethod_New(&method_def_flag, NULL, NULL, NULL);
}

static PyObject *
c_cmethod(PyObject *self, PyObject *cls)
{
    return PyCMethod_New(&method_def_flag, self, NULL, (PyTypeObject *)cls);
}

static PyObject *
c_info(PyObject *self, PyObject *func)
{
    int flags = PyCFunction_GetFlags(func);
    if (flags == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *bound = PyCFunction_GetSelf(func);
    PyCFunction meth = PyCFunction_GetFunction(func);
    return Py_BuildValue("(iOOOO)", flags, bound ? bound : Py_None,
                         meth == (PyCFunction)f_noargs ? Py_True : Py_False,
                         PyCFunction_GET_SELF(func) == bound ? Py_True : Py_False,
                         PyCFunction_GET_CLASS(func) ? (PyObject *)PyCFunction_GET_CLASS(func)
                                                     : Py_None);
}

static PyObject *
c_get_function_bad(PyObject *self, PyObject *arg)
{
    if (PyCFunction_GetFunction(arg) == NULL && PyErr_Occurred()) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_get_self_bad(PyObject *self, PyObject *arg)
{
    PyObject *result = PyCFunction_GetSelf(arg);
    if (result == NULL && PyErr_Occurred()) {
        return NULL;
    }
    return Py_NewRef(result ? result : Py_None);
}

/* ---- calling from C ---- */

static PyObject *
c_call(PyObject *self, PyObject *args)
{
    PyObject *callable, *posargs, *kwargs = NULL;
    if (!PyArg_ParseTuple(args, "OO|O", &callable, &posargs, &kwargs)) {
        return NULL;
    }
    return PyObject_Call(callable, posargs, kwargs == Py_None ? NULL : kwargs);
}

static PyObject *
c_call_object(PyObject *self, PyObject *args)
{
    PyObject *callable, *posargs;
    if (!PyArg_ParseTuple(args, "OO", &callable, &posargs)) {
        return NULL;
    }
    return PyObject_CallObject(callable, posargs == Py_None ? NULL : posargs);
}

static PyObject *
c_call_no_args(PyObject *self, PyObject *callable)
{
    return PyObject_CallNoArgs(callable);
}

static PyObject *
c_call_one_arg(PyObject *self, PyObject *args)
{
    PyObject *callable, *arg;
    if (!PyArg_ParseTuple(args, "OO", &callable, &arg)) {
        return NULL;
    }
    return PyObject_CallOneArg(callable, arg);
}

/* vectorcall(callable, positional_tuple, kwnames_or_None, kwvalues_tuple, offset_flag) */
static PyObject *
c_vectorcall(PyObject *self, PyObject *args)
{
    PyObject *callable, *positional, *kwnames, *kwvalues;
    int offset;
    if (!PyArg_ParseTuple(args, "OO!OO!p", &callable, &PyTuple_Type, &positional, &kwnames,
                          &PyTuple_Type, &kwvalues, &offset)) {
        return NULL;
    }
    PyObject *stack[17];
    Py_ssize_t nargs = PyTuple_GET_SIZE(positional), nkw = PyTuple_GET_SIZE(kwvalues);
    if (nargs + nkw > 16) {
        PyErr_SetString(PyExc_ValueError, "too many");
        return NULL;
    }
    stack[0] = Py_None;
    for (Py_ssize_t i = 0; i < nargs; i++) {
        stack[1 + i] = PyTuple_GET_ITEM(positional, i);
    }
    for (Py_ssize_t i = 0; i < nkw; i++) {
        stack[1 + nargs + i] = PyTuple_GET_ITEM(kwvalues, i);
    }
    size_t nargsf = (size_t)nargs | (offset ? PY_VECTORCALL_ARGUMENTS_OFFSET : 0);
    PyObject *result = PyObject_Vectorcall(callable, stack + 1, nargsf,
                                           kwnames == Py_None ? NULL : kwnames);
    if (stack[0] != Py_None) {
        Py_XDECREF(result);
        PyErr_SetString(PyExc_AssertionError, "args[-1] not restored");
        return NULL;
    }
    return result;
}

static PyObject *
c_vectorcall_dict(PyObject *self, PyObject *args)
{
    PyObject *callable, *positional, *kwargs;
    if (!PyArg_ParseTuple(args, "OO!O", &callable, &PyTuple_Type, &positional, &kwargs)) {
        return NULL;
    }
    PyObject *stack[16];
    Py_ssize_t nargs = PyTuple_GET_SIZE(positional);
    if (nargs > 16) {
        PyErr_SetString(PyExc_ValueError, "too many");
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nargs; i++) {
        stack[i] = PyTuple_GET_ITEM(positional, i);
    }
    return PyObject_VectorcallDict(callable, stack, (size_t)nargs,
                                   kwargs == Py_None ? NULL : kwargs);
}

/* vectorcall_method(name, positional_tuple_including_self, kwnames_or_None, kwvalues) */
static PyObject *
c_vectorcall_method(PyObject *self, PyObject *args)
{
    PyObject *name, *positional, *kwnames, *kwvalues;
    if (!PyArg_ParseTuple(args, "OO!OO!", &name, &PyTuple_Type, &positional, &kwnames,
                          &PyTuple_Type, &kwvalues)) {
        return NULL;
    }
    PyObject *stack[16];
    Py_ssize_t nargs = PyTuple_GET_SIZE(positional), nkw = PyTuple_GET_SIZE(kwvalues);
    if (nargs + nkw > 16) {
        PyErr_SetString(PyExc_ValueError, "too many");
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nargs; i++) {
        stack[i] = PyTuple_GET_ITEM(positional, i);
    }
    for (Py_ssize_t i = 0; i < nkw; i++) {
        stack[nargs + i] = PyTuple_GET_ITEM(kwvalues, i);
    }
    return PyObject_VectorcallMethod(name, stack, (size_t)nargs,
                                     kwnames == Py_None ? NULL : kwnames);
}

static PyObject *
c_method_no_args(PyObject *self, PyObject *args)
{
    PyObject *obj, *name;
    if (!PyArg_ParseTuple(args, "OU", &obj, &name)) {
        return NULL;
    }
    return PyObject_CallMethodNoArgs(obj, name);
}

static PyObject *
c_vectorcall_call(PyObject *self, PyObject *args)
{
    PyObject *callable, *positional, *kwargs;
    if (!PyArg_ParseTuple(args, "OO!O", &callable, &PyTuple_Type, &positional, &kwargs)) {
        return NULL;
    }
    return PyVectorcall_Call(callable, positional, kwargs == Py_None ? NULL : kwargs);
}

static PyObject *
c_has_vectorcall(PyObject *self, PyObject *callable)
{
    return PyBool_FromLong(PyVectorcall_Function(callable) != NULL);
}

static PyObject *
c_callable(PyObject *self, PyObject *obj)
{
    return PyLong_FromLong(PyCallable_Check(obj));
}

static PyObject *
c_nargs(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    size_t with_flag = 3 | PY_VECTORCALL_ARGUMENTS_OFFSET;
    return Py_BuildValue("(nn)", PyVectorcall_NARGS(with_flag), (PyVectorcall_NARGS)(with_flag));
}

/* ---- method-like objects ---- */

static PyObject *
c_method_new(PyObject *self, PyObject *args)
{
    PyObject *func, *obj;
    if (!PyArg_ParseTuple(args, "OO", &func, &obj)) {
        return NULL;
    }
    return PyMethod_New(func, obj == Py_None ? NULL : obj);
}

static PyObject *
c_method_parts(PyObject *self, PyObject *method)
{
    PyObject *func = PyMethod_Function(method);
    if (func == NULL) {
        return NULL;
    }
    PyObject *obj = PyMethod_Self(method);
    if (obj == NULL) {
        return NULL;
    }
    return Py_BuildValue("(OOO)", func, obj,
                         PyMethod_GET_FUNCTION(method) == func ? Py_True : Py_False);
}

static PyObject *
c_staticmethod(PyObject *self, PyObject *func)
{
    return PyStaticMethod_New(func);
}

static PyObject *
c_classmethod(PyObject *self, PyObject *func)
{
    return PyClassMethod_New(func);
}

static PyObject *
c_instancemethod(PyObject *self, PyObject *func)
{
    return PyInstanceMethod_New(func);
}

static PyObject *
c_instancemethod_function(PyObject *self, PyObject *im)
{
    PyObject *func = PyInstanceMethod_Function(im);
    return func ? Py_NewRef(func) : NULL;
}

static PyObject *
c_dictproxy(PyObject *self, PyObject *mapping)
{
    return PyDictProxy_New(mapping);
}

/* ---- PyFunction ---- */

static PyObject *
c_function_parts(PyObject *self, PyObject *func)
{
    PyObject *code = PyFunction_GetCode(func);
    if (code == NULL) {
        return NULL;
    }
    PyObject *globals = PyFunction_GetGlobals(func);
    PyObject *module = PyFunction_GetModule(func);
    PyObject *defaults = PyFunction_GetDefaults(func);
    PyObject *kwdefaults = PyFunction_GetKwDefaults(func);
    PyObject *closure = PyFunction_GetClosure(func);
    return Py_BuildValue("(OOOOOOO)", code, globals ? globals : Py_None,
                         module ? module : Py_None, defaults ? defaults : Py_None,
                         kwdefaults ? kwdefaults : Py_None, closure ? closure : Py_None,
                         PyFunction_GET_CODE(func) == code ? Py_True : Py_False);
}

static PyObject *
c_function_set_defaults(PyObject *self, PyObject *args)
{
    PyObject *func, *defaults;
    if (!PyArg_ParseTuple(args, "OO", &func, &defaults)) {
        return NULL;
    }
    if (PyFunction_SetDefaults(func, defaults) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_function_set_kwdefaults(PyObject *self, PyObject *args)
{
    PyObject *func, *defaults;
    if (!PyArg_ParseTuple(args, "OO", &func, &defaults)) {
        return NULL;
    }
    if (PyFunction_SetKwDefaults(func, defaults) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_function_new(PyObject *self, PyObject *args)
{
    PyObject *code, *globals, *qualname = NULL;
    if (!PyArg_ParseTuple(args, "OO|O", &code, &globals, &qualname)) {
        return NULL;
    }
    if (qualname != NULL) {
        return PyFunction_NewWithQualName(code, globals, qualname);
    }
    return PyFunction_New(code, globals);
}

/* ---- a type with methods of every kind ---- */

typedef struct {
    PyObject_HEAD
    long value;
} ThingObject;

static PyObject *
thing_noargs(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((ThingObject *)self)->value);
}

static PyObject *
thing_o(PyObject *self, PyObject *arg)
{
    return Py_BuildValue("(lO)", ((ThingObject *)self)->value, arg);
}

static PyObject *
thing_varargs(PyObject *self, PyObject *args)
{
    return Py_BuildValue("(sO)", "varargs", args);
}

static PyObject *
thing_varargs_kw(PyObject *self, PyObject *args, PyObject *kwargs)
{
    return Py_BuildValue("(sOO)", "varargs_kw", args, kwargs ? kwargs : Py_None);
}

static PyObject *
thing_fast(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    return pack_vector("fast", NULL, args, nargs, NULL);
}

static PyObject *
thing_fast_kw(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    return pack_vector("fast_kw", NULL, args, nargs, kwnames);
}

static PyObject *
thing_defining(PyObject *self, PyTypeObject *cls, PyObject *const *args, Py_ssize_t nargs,
               PyObject *kwnames)
{
    return Py_BuildValue("(sOn)", cls->tp_name, Py_TYPE(self), nargs);
}

static PyObject *
thing_cm(PyObject *cls, PyObject *args)
{
    return Py_BuildValue("(sOO)", "cm", cls, args);
}

static PyObject *
thing_sm(PyObject *self, PyObject *args)
{
    return Py_BuildValue("(sOO)", "sm", self ? self : Py_None, args);
}

static PyObject *
thing_null(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return NULL;
}

static PyObject *
thing_cm_null(PyObject *cls, PyObject *Py_UNUSED(ignored))
{
    return NULL;
}

static PyMethodDef thing_methods[] = {
    {"noargs", thing_noargs, METH_NOARGS, "noargs($self, /)\n--\n\nReturn the value."},
    {"o", thing_o, METH_O, NULL},
    {"varargs", thing_varargs, METH_VARARGS, NULL},
    {"varargs_kw", (PyCFunction)(void (*)(void))thing_varargs_kw, METH_VARARGS | METH_KEYWORDS, NULL},
    {"fast", (PyCFunction)(void (*)(void))thing_fast, METH_FASTCALL, NULL},
    {"fast_kw", (PyCFunction)(void (*)(void))thing_fast_kw, METH_FASTCALL | METH_KEYWORDS, NULL},
    {"defining", (PyCFunction)(void (*)(void))thing_defining, METH_METHOD | METH_FASTCALL | METH_KEYWORDS, NULL},
    {"cm", thing_cm, METH_CLASS | METH_VARARGS, "A class method."},
    {"sm", thing_sm, METH_STATIC | METH_VARARGS, "A static method."},
    {"null", thing_null, METH_NOARGS, NULL},
    {"cm_null", thing_cm_null, METH_CLASS | METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int
thing_init(PyObject *self, PyObject *args, PyObject *kwargs)
{
    long value = 0;
    if (!PyArg_ParseTuple(args, "|l", &value)) {
        return -1;
    }
    ((ThingObject *)self)->value = value;
    return 0;
}

static PyTypeObject Thing_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "callables.Thing",
    .tp_basicsize = sizeof(ThingObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_methods = thing_methods,
    .tp_init = thing_init,
    .tp_new = PyType_GenericNew,
};

/* ---- descriptors created from C ---- */

static PyObject *
c_descriptors(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *method = PyDescr_NewMethod(&Thing_Type, &thing_methods[0]);
    if (method == NULL) {
        return NULL;
    }
    PyObject *cm = PyDescr_NewClassMethod(&Thing_Type, &thing_methods[7]);
    if (cm == NULL) {
        Py_DECREF(method);
        return NULL;
    }
    PyObject *result = Py_BuildValue("(OOOOii)", method, cm, PyDescr_NAME(method),
                                     (PyObject *)PyDescr_TYPE(method), PyDescr_IsData(method),
                                     PyDescr_IsData(cm));
    Py_DECREF(method);
    Py_DECREF(cm);
    return result;
}

static PyObject *
c_descr_bad_flags(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyDescr_NewMethod(&Thing_Type, &bad_flags_def);
}

static PyMethodDef callables_functions[] = {
    {"noargs", f_noargs, METH_NOARGS, NULL},
    {"o", f_o, METH_O, NULL},
    {"varargs", f_varargs, METH_VARARGS, NULL},
    {"varargs_kw", (PyCFunction)(void (*)(void))f_varargs_kw, METH_VARARGS | METH_KEYWORDS, NULL},
    {"fast", (PyCFunction)(void (*)(void))f_fast, METH_FASTCALL, NULL},
    {"fast_kw", (PyCFunction)(void (*)(void))f_fast_kw, METH_FASTCALL | METH_KEYWORDS, NULL},
    {"null", f_null, METH_NOARGS, NULL},
    {"result_and_error", f_result_and_error, METH_NOARGS, NULL},
    {"raise_key", f_raise, METH_O, NULL},
    {"new_bad_flags", c_new_bad_flags, METH_NOARGS, NULL},
    {"new_plain", c_new_plain, METH_O, NULL},
    {"cmethod_no_flag", c_cmethod_no_flag, METH_O, NULL},
    {"cmethod_no_class", c_cmethod_no_class, METH_NOARGS, NULL},
    {"cmethod", c_cmethod, METH_O, NULL},
    {"info", c_info, METH_O, NULL},
    {"get_function_bad", c_get_function_bad, METH_O, NULL},
    {"get_self_bad", c_get_self_bad, METH_O, NULL},
    {"call", c_call, METH_VARARGS, NULL},
    {"call_object", c_call_object, METH_VARARGS, NULL},
    {"call_no_args", c_call_no_args, METH_O, NULL},
    {"call_one_arg", c_call_one_arg, METH_VARARGS, NULL},
    {"vectorcall", c_vectorcall, METH_VARARGS, NULL},
    {"vectorcall_dict", c_vectorcall_dict, METH_VARARGS, NULL},
    {"vectorcall_method", c_vectorcall_method, METH_VARARGS, NULL},
    {"method_no_args", c_method_no_args, METH_VARARGS, NULL},
    {"vectorcall_call", c_vectorcall_call, METH_VARARGS, NULL},
    {"has_vectorcall", c_has_vectorcall, METH_O, NULL},
    {"callable", c_callable, METH_O, NULL},
    {"nargs", c_nargs, METH_NOARGS, NULL},
    {"method_new", c_method_new, METH_VARARGS, NULL},
    {"method_parts", c_method_parts, METH_O, NULL},
    {"staticmethod", c_staticmethod, METH_O, NULL},
    {"classmethod", c_classmethod, METH_O, NULL},
    {"instancemethod", c_instancemethod, METH_O, NULL},
    {"instancemethod_function", c_instancemethod_function, METH_O, NULL},
    {"dictproxy", c_dictproxy, METH_O, NULL},
    {"function_parts", c_function_parts, METH_O, NULL},
    {"function_set_defaults", c_function_set_defaults, METH_VARARGS, NULL},
    {"function_set_kwdefaults", c_function_set_kwdefaults, METH_VARARGS, NULL},
    {"function_new", c_function_new, METH_VARARGS, NULL},
    {"descriptors", c_descriptors, METH_NOARGS, NULL},
    {"descr_bad_flags", c_descr_bad_flags, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef callables_module = {
    PyModuleDef_HEAD_INIT, "callables", NULL, -1, callables_functions,
};

PyMODINIT_FUNC
PyInit_callables(void)
{
    if (PyType_Ready(&Thing_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&callables_module);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Thing", (PyObject *)&Thing_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
