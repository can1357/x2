/* Objects a C call makes for one operation and C code that keeps them (ADR 0125 §12–§14):
 * bound methods PyObject_GenericGetAttr makes inside a C tp_getattro, METH_VARARGS argument
 * tuples, borrowed list items kept across a list mutation, instances of a type whose
 * tp_alloc is its own, and memoryview buffers C holds while Python code runs. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *kept_method;   /* a bound method C keeps */
static PyObject *kept_args;     /* an argument tuple C keeps */
static long allocs, deallocs;   /* Counted's tp_alloc and tp_dealloc calls */

/* ---- Meth: attribute lookup through a C tp_getattro ------------------------------------ */

typedef struct {
    PyObject_HEAD
    long hits;
} Meth;

static PyObject *
meth_hit(PyObject *op, PyObject *unused)
{
    ((Meth *)op)->hits++;
    return PyLong_FromLong(((Meth *)op)->hits);
}

static PyObject *
meth_echo(PyObject *op, PyObject *arg)
{
    return Py_BuildValue("(lO)", ((Meth *)op)->hits, arg);
}

static PyObject *
meth_owner(PyObject *op, PyTypeObject *cls, PyObject *const *args, Py_ssize_t nargs,
           PyObject *kwnames)
{
    return PyUnicode_FromFormat("%s:%zd", _PyType_Name(cls), nargs);
}

/* "boom" raises AttributeError, "fail" a ValueError, "dyn" is computed; everything else is
 * the generic lookup. */
static PyObject *
meth_getattro(PyObject *op, PyObject *name)
{
    if (PyUnicode_CompareWithASCIIString(name, "boom") == 0) {
        PyErr_Format(PyExc_AttributeError, "no boom on %s", Py_TYPE(op)->tp_name);
        return NULL;
    }
    if (PyUnicode_CompareWithASCIIString(name, "fail") == 0) {
        PyErr_SetString(PyExc_ValueError, "getattro failed");
        return NULL;
    }
    if (PyUnicode_CompareWithASCIIString(name, "dyn") == 0) {
        return PyLong_FromLong(((Meth *)op)->hits * 10);
    }
    return PyObject_GenericGetAttr(op, name);
}

static PyMethodDef meth_methods[] = {
    {"hit", meth_hit, METH_NOARGS, NULL},
    {"echo", meth_echo, METH_O, "echo(x) -> (hits, x)"},
    {"owner", _PyCFunction_CAST(meth_owner), METH_METHOD | METH_FASTCALL | METH_KEYWORDS, NULL},
    {NULL},
};

static PyType_Slot meth_slots[] = {
    {Py_tp_getattro, meth_getattro},
    {Py_tp_methods, meth_methods},
    {0, NULL},
};

static PyType_Spec meth_spec = {
    "t_percall.Meth", sizeof(Meth), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE, meth_slots,
};

static PyObject *
other_fast(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    return PyLong_FromSsize_t(nargs);
}

/* This explicitly installs the default getter (distinct from inheriting object). */
static PyMethodDef other_methods[] = {
    {"hit", meth_hit, METH_NOARGS, NULL},
    {"echo", meth_echo, METH_O, NULL},
    {"fast", _PyCFunction_CAST(other_fast), METH_FASTCALL, NULL},
    {NULL},
};

static PyType_Slot other_slots[] = {
    {Py_tp_getattro, PyObject_GenericGetAttr},
    {Py_tp_methods, other_methods},
    {0, NULL},
};

static PyType_Spec other_spec = {
    "t_percall.Other", sizeof(Meth), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE, other_slots,
};

/* Looks `name` up on `obj` from C and keeps the result: what C sees of it. */
static PyObject *
keep_attr(PyObject *self, PyObject *args)
{
    PyObject *obj, *name;
    if (!PyArg_ParseTuple(args, "OU", &obj, &name)) {
        return NULL;
    }
    PyObject *found = PyObject_GetAttr(obj, name);
    if (found == NULL) {
        return NULL;
    }
    Py_XSETREF(kept_method, found);
    if (!PyCFunction_Check(found)) {
        return Py_BuildValue("(s)", "not a builtin");
    }
    PyCFunction meth = PyCFunction_GetFunction(found);
    return Py_BuildValue("(sOiiOO)", PyCFunction_GET_FUNCTION(found) == meth ? "same" : "other",
                         PyCFunction_GET_SELF(found) == obj ? Py_True : Py_False,
                         PyCFunction_GET_FLAGS(found) & (METH_NOARGS | METH_O | METH_METHOD),
                         Py_REFCNT(found) == 1,
                         PyCMethod_Check(found) ? Py_True : Py_False,
                         PyCMethod_Check(found) && PyCFunction_GET_CLASS(found) == Py_TYPE(obj)
                             ? Py_True
                             : Py_False);
}

/* Calls the kept method from C with `args` (a tuple). */
static PyObject *
call_kept(PyObject *self, PyObject *args)
{
    if (kept_method == NULL) {
        Py_RETURN_NONE;
    }
    return PyObject_Call(kept_method, args, NULL);
}

/* The kept method itself (it crosses into Python). */
static PyObject *
get_kept(PyObject *self, PyObject *unused)
{
    return kept_method == NULL ? Py_NewRef(Py_None) : Py_NewRef(kept_method);
}

static PyObject *
is_kept(PyObject *self, PyObject *arg)
{
    return PyBool_FromLong(arg == kept_method);
}

static PyObject *
drop_kept(PyObject *self, PyObject *unused)
{
    Py_CLEAR(kept_method);
    Py_CLEAR(kept_args);
    Py_RETURN_NONE;
}

/* PyObject_GenericGetAttr called directly, the result called through vectorcall and dropped,
 * `n` times; the sum of the results. */
static PyObject *
generic_calls(PyObject *self, PyObject *args)
{
    PyObject *obj, *name;
    long n;
    if (!PyArg_ParseTuple(args, "OUl", &obj, &name, &n)) {
        return NULL;
    }
    long total = 0;
    for (long i = 0; i < n; i++) {
        PyObject *found = PyObject_GenericGetAttr(obj, name);
        if (found == NULL) {
            return NULL;
        }
        PyObject *result = PyObject_Vectorcall(found, NULL, 0, NULL);
        Py_DECREF(found);
        if (result == NULL) {
            return NULL;
        }
        total += PyLong_AsLong(result);
        Py_DECREF(result);
        if (PyErr_Occurred()) {
            return NULL;
        }
    }
    return PyLong_FromLong(total);
}

/* ---- METH_VARARGS argument tuples ----------------------------------------------------- */

static PyObject *
va_keep(PyObject *self, PyObject *args)
{
    Py_XSETREF(kept_args, Py_NewRef(args));
    return Py_BuildValue("(nO)", PyTuple_GET_SIZE(args),
                         PyTuple_GET_SIZE(args) == 0 || Py_REFCNT(args) == 2 ? Py_True
                                                                            : Py_False);
}

static PyObject *
va_kept(PyObject *self, PyObject *unused)
{
    return kept_args == NULL ? Py_NewRef(Py_None) : Py_NewRef(kept_args);
}

static PyObject *
va_is_kept(PyObject *self, PyObject *arg)
{
    return PyBool_FromLong(arg == kept_args);
}

/* Returns its argument tuple. */
static PyObject *
va_same(PyObject *self, PyObject *args)
{
    return Py_NewRef(args);
}

/* PyObject_Call can pass this caller-owned tuple (and keyword dict) straight to a C builtin. */
static PyObject *
call_tuple(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    if (nargs != 2 && nargs != 3) {
        PyErr_SetString(PyExc_TypeError, "call_tuple expects a callable, args and optional kwargs");
        return NULL;
    }
    return PyObject_Call(args[0], args[1], nargs == 3 ? args[2] : NULL);
}

/* Unique while the call runs, as CPython makes it. */
static PyObject *
va_unique(PyObject *self, PyObject *args)
{
    return PyBool_FromLong(PyTuple_GET_SIZE(args) == 0 || Py_REFCNT(args) == 1);
}

/* Passes its argument tuple to the Python callable args[0], then reads its items again. */
static PyObject *
va_callback(PyObject *self, PyObject *args)
{
    if (PyTuple_GET_SIZE(args) < 1) {
        PyErr_SetString(PyExc_TypeError, "va_callback needs a callable");
        return NULL;
    }
    PyObject *result = PyObject_CallOneArg(PyTuple_GET_ITEM(args, 0), args);
    if (result == NULL) {
        return NULL;
    }
    Py_ssize_t size = PyTuple_GET_SIZE(args);
    PyObject *last = Py_NewRef(PyTuple_GET_ITEM(args, size - 1));
    return Py_BuildValue("(NN)", result, last);
}

static PyObject *
va_kw(PyObject *self, PyObject *args, PyObject *kwargs)
{
    Py_XSETREF(kept_args, Py_NewRef(args));
    return Py_BuildValue("(OO)", args, kwargs ? kwargs : Py_None);
}

/* ---- borrowed list items -------------------------------------------------------------- */

/* Borrows item `i` of `list`, calls `mutate(list)` (which replaces it; the caller still
 * holds the old item elsewhere), then compares the borrowed pointer with `expected`. */
static PyObject *
list_borrow_across(PyObject *self, PyObject *args)
{
    PyObject *list, *mutate, *expected;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "O!nOO", &PyList_Type, &list, &i, &mutate, &expected)) {
        return NULL;
    }
    PyObject *borrowed = PyList_GET_ITEM(list, i);
    PyObject *again = PyList_GET_ITEM(list, i);
    PyObject *checked = PyList_GetItem(list, i);
    PyObject *result = PyObject_CallOneArg(mutate, list);
    if (result == NULL) {
        return NULL;
    }
    Py_DECREF(result);
    PyObject *now = PyList_GET_ITEM(list, i);
    int equal = PyObject_RichCompareBool(borrowed, expected, Py_EQ);
    if (equal < 0) {
        return NULL;
    }
    return Py_BuildValue("(OOOOO)", borrowed == again ? Py_True : Py_False,
                         borrowed == checked ? Py_True : Py_False,
                         borrowed == expected ? Py_True : Py_False,
                         equal ? Py_True : Py_False, now);
}

/* Borrows every item of `list`, appends to it from C (the array may move), and sums the
 * borrowed items (still held by the list) as C longs. */
static PyObject *
list_borrow_grow(PyObject *self, PyObject *arg)
{
    if (!PyList_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "a list");
        return NULL;
    }
    Py_ssize_t n = PyList_GET_SIZE(arg);
    PyObject **items = PyMem_Malloc(sizeof(PyObject *) * (n ? n : 1));
    if (items == NULL) {
        return PyErr_NoMemory();
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        items[i] = PyList_GET_ITEM(arg, i);
    }
    for (Py_ssize_t i = 0; i < 100; i++) {
        PyObject *v = PyLong_FromSsize_t(1000000 + i);
        if (v == NULL || PyList_Append(arg, v) < 0) {
            Py_XDECREF(v);
            PyMem_Free(items);
            return NULL;
        }
        Py_DECREF(v);
    }
    long total = 0;
    int same = 1;
    for (Py_ssize_t i = 0; i < n; i++) {
        total += PyLong_AsLong(items[i]);
        same &= items[i] == PyList_GET_ITEM(arg, i);
    }
    PyMem_Free(items);
    if (PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(lO)", total, same ? Py_True : Py_False);
}

/* ---- Counted: a type whose tp_alloc is its own ---------------------------------------- */

typedef struct {
    PyObject_HEAD
    long serial;
} Counted;

static PyObject *
counted_alloc(PyTypeObject *type, Py_ssize_t nitems)
{
    PyObject *obj = PyType_GenericAlloc(type, nitems);
    if (obj != NULL) {
        ((Counted *)obj)->serial = ++allocs;
    }
    return obj;
}

static void
counted_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    deallocs++;
    tp->tp_free(op);
    Py_DECREF(tp);
}

static PyObject *
counted_serial(PyObject *op, void *closure)
{
    return PyLong_FromLong(((Counted *)op)->serial);
}

static PyGetSetDef counted_getset[] = {
    {"serial", counted_serial, NULL, NULL, NULL},
    {NULL},
};

static PyType_Slot counted_slots[] = {
    {Py_tp_alloc, counted_alloc},
    {Py_tp_new, PyType_GenericNew},
    {Py_tp_dealloc, counted_dealloc},
    {Py_tp_getset, counted_getset},
    {0, NULL},
};

static PyType_Spec counted_spec = {
    "t_percall.Counted", sizeof(Counted), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    counted_slots,
};

static PyObject *
counts(PyObject *self, PyObject *unused)
{
    return Py_BuildValue("(ll)", allocs, deallocs);
}

/* ---- Python operators dispatched to C slots ------------------------------------------ */

static PyObject *
numeric_add(PyObject *a, PyObject *b)
{
    if (PyCallable_Check(b)) {
        return PyObject_CallOneArg(b, a);
    }
    if (PyLong_Check(a)) {
        return PyUnicode_FromString("C reflected");
    }
    if (PyLong_Check(b)) {
        if (PyLong_AsLong(b) == 13) {
            PyErr_SetString(PyExc_ArithmeticError, "C add raised");
            return NULL;
        }
        if (PyErr_Occurred()) {
            return NULL;
        }
        return PyUnicode_FromString("C add");
    }
    if (Py_TYPE(a) == Py_TYPE(b)) {
        return PyUnicode_FromString("C pair");
    }
    Py_RETURN_NOTIMPLEMENTED;
}

static PyObject *
numeric_neg(PyObject *self)
{
    return PyUnicode_FromString("C neg");
}

static PyObject *
numeric_compare(PyObject *a, PyObject *b, int op)
{
    if (op == Py_LT && PyLong_Check(b)) {
        return PyUnicode_FromString("C less");
    }
    Py_RETURN_NOTIMPLEMENTED;
}

static PyType_Slot numeric_slots[] = {
    {Py_nb_add, numeric_add},
    {Py_nb_negative, numeric_neg},
    {Py_tp_richcompare, numeric_compare},
    {0, NULL},
};

static PyType_Spec numeric_spec = {
    "t_percall.Numeric", sizeof(PyObject), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE, numeric_slots,
};

/* ---- a buffer C holds across Python code -------------------------------------------- */

static Py_buffer held_view;
static int holding;

/* PyObject_GetBuffer(obj, flags) kept in a static: what C sees of the view. */
static PyObject *
hold_buffer(PyObject *self, PyObject *args)
{
    PyObject *obj;
    int flags;
    if (!PyArg_ParseTuple(args, "Oi", &obj, &flags)) {
        return NULL;
    }
    if (holding) {
        PyBuffer_Release(&held_view);
        holding = 0;
    }
    if (PyObject_GetBuffer(obj, &held_view, flags) < 0) {
        return NULL;
    }
    holding = 1;
    return Py_BuildValue("(nniiOOy#)", held_view.len, held_view.itemsize, held_view.readonly,
                         held_view.ndim, held_view.format ? Py_True : Py_False,
                         held_view.shape ? Py_True : Py_False, (char *)held_view.buf,
                         held_view.len);
}

static PyObject *
held_bytes(PyObject *self, PyObject *unused)
{
    if (!holding) {
        Py_RETURN_NONE;
    }
    return PyBytes_FromStringAndSize(held_view.buf, held_view.len);
}

/* Writes `byte` at offset 0 through the held view. */
static PyObject *
write_held(PyObject *self, PyObject *arg)
{
    long byte = PyLong_AsLong(arg);
    if (byte == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (holding && held_view.len > 0 && !held_view.readonly) {
        ((char *)held_view.buf)[0] = (char)byte;
    }
    Py_RETURN_NONE;
}

static PyObject *
release_held(PyObject *self, PyObject *unused)
{
    if (holding) {
        PyBuffer_Release(&held_view);
        holding = 0;
    }
    Py_RETURN_NONE;
}

/* GetBuffer + Release of `obj` `n` times; the total length seen. */
static PyObject *
buffer_loop(PyObject *self, PyObject *args)
{
    PyObject *obj;
    long n;
    if (!PyArg_ParseTuple(args, "Ol", &obj, &n)) {
        return NULL;
    }
    Py_ssize_t total = 0;
    for (long i = 0; i < n; i++) {
        Py_buffer view;
        if (PyObject_GetBuffer(obj, &view, PyBUF_SIMPLE) < 0) {
            return NULL;
        }
        total += view.len;
        PyBuffer_Release(&view);
    }
    return PyLong_FromSsize_t(total);
}

/* ---- module ----------------------------------------------------------------------------- */

static PyMethodDef methods[] = {
    {"keep_attr", keep_attr, METH_VARARGS, NULL},
    {"call_kept", call_kept, METH_VARARGS, NULL},
    {"get_kept", get_kept, METH_NOARGS, NULL},
    {"is_kept", is_kept, METH_O, NULL},
    {"drop_kept", drop_kept, METH_NOARGS, NULL},
    {"generic_calls", generic_calls, METH_VARARGS, NULL},
    {"va_keep", va_keep, METH_VARARGS, NULL},
    {"va_kept", va_kept, METH_NOARGS, NULL},
    {"va_is_kept", va_is_kept, METH_O, NULL},
    {"va_same", va_same, METH_VARARGS, NULL},
    {"call_tuple", _PyCFunction_CAST(call_tuple), METH_FASTCALL, NULL},
    {"va_unique", va_unique, METH_VARARGS, NULL},
    {"va_callback", va_callback, METH_VARARGS, NULL},
    {"va_kw", _PyCFunction_CAST(va_kw), METH_VARARGS | METH_KEYWORDS, NULL},
    {"list_borrow_across", list_borrow_across, METH_VARARGS, NULL},
    {"list_borrow_grow", list_borrow_grow, METH_O, NULL},
    {"counts", counts, METH_NOARGS, NULL},
    {"hold_buffer", hold_buffer, METH_VARARGS, NULL},
    {"held_bytes", held_bytes, METH_NOARGS, NULL},
    {"write_held", write_held, METH_O, NULL},
    {"release_held", release_held, METH_NOARGS, NULL},
    {"buffer_loop", buffer_loop, METH_VARARGS, NULL},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    PyObject *meth = PyType_FromModuleAndSpec(module, &meth_spec, NULL);
    if (meth == NULL || PyModule_Add(module, "Meth", meth) < 0) {
        return -1;
    }
    PyObject *other = PyType_FromModuleAndSpec(module, &other_spec, NULL);
    if (other == NULL || PyModule_Add(module, "Other", other) < 0) {
        return -1;
    }
    PyObject *counted = PyType_FromModuleAndSpec(module, &counted_spec, NULL);
    if (counted == NULL || PyModule_Add(module, "Counted", counted) < 0) {
        return -1;
    }
    PyObject *numeric = PyType_FromModuleAndSpec(module, &numeric_spec, NULL);
    return PyModule_Add(module, "Numeric", numeric);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_percall", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_t_percall(void)
{
    return PyModuleDef_Init(&module_def);
}
