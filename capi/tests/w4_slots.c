/* W4 slots: forward wrappers of C slots (Python calls C) and reverse slots (C calls the
 * slots of builtin, Python-class and C-type objects directly). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

typedef struct {
    PyObject_HEAD
    long value;
} NumObject;

static PyObject *
num_repr(PyObject *self)
{
    return PyUnicode_FromFormat("Num(%ld)", ((NumObject *)self)->value);
}

static Py_hash_t
num_hash(PyObject *self)
{
    long value = ((NumObject *)self)->value;
    return value == -1 ? -2 : value;
}

static PyObject *
num_tag(const char *tag, PyObject *a, PyObject *b)
{
    return Py_BuildValue("(sOO)", tag, a, b);
}

static PyObject *num_add(PyObject *a, PyObject *b) { return num_tag("add", a, b); }
static PyObject *num_sub(PyObject *a, PyObject *b) { return num_tag("sub", a, b); }

static PyObject *
num_pow(PyObject *a, PyObject *b, PyObject *c)
{
    return Py_BuildValue("(sOOO)", "pow", a, b, c);
}

static PyObject *
num_richcompare(PyObject *a, PyObject *b, int op)
{
    return Py_BuildValue("(siO)", "cmp", op, b);
}

static Py_ssize_t num_length(PyObject *self) { return 5; }

static PyObject *
num_item(PyObject *self, Py_ssize_t index)
{
    if (index >= 5) {
        PyErr_SetString(PyExc_IndexError, "Num index out of range");
        return NULL;
    }
    return PyLong_FromSsize_t(index * 10);
}

static int
num_ass_subscript(PyObject *self, PyObject *key, PyObject *value)
{
    if (value == NULL) {
        return PyObject_SetAttrString(self, "last", Py_BuildValue("(sO)", "del", key));
    }
    return PyObject_SetAttrString(self, "last", Py_BuildValue("(sOO)", "set", key, value));
}

static PyObject *
num_descr_get(PyObject *self, PyObject *instance, PyObject *owner)
{
    return Py_BuildValue("(sOO)", "get", instance ? instance : Py_None, owner ? owner : Py_None);
}

static PyObject *
num_call(PyObject *self, PyObject *args, PyObject *kwargs)
{
    return Py_BuildValue("(sOO)", "call", args, kwargs ? kwargs : Py_None);
}

static int
num_init(PyObject *self, PyObject *args, PyObject *kwargs)
{
    long value = 0;
    if (!PyArg_ParseTuple(args, "|l", &value)) {
        return -1;
    }
    ((NumObject *)self)->value = value;
    return 0;
}

static PyObject *
num_iternext(PyObject *self)
{
    NumObject *num = (NumObject *)self;
    if (num->value <= 0) {
        return NULL;
    }
    return PyLong_FromLong(num->value--);
}

static PyObject *
num_null_result(PyObject *self)
{
    return NULL;
}

static PyObject *
num_get_last(PyObject *self, void *closure)
{
    PyObject *dict = PyObject_GenericGetDict(self, NULL);
    if (dict == NULL) {
        return NULL;
    }
    PyObject *last = PyDict_GetItemString(dict, "last");
    Py_DECREF(dict);
    return Py_NewRef(last ? last : Py_None);
}

static PyGetSetDef num_getset[] = {
    {"recorded", num_get_last, NULL, NULL, NULL},
    {NULL},
};

static int
num_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(self));
    return PyObject_VisitManagedDict(self, visit, arg);
}

static int
num_clear(PyObject *self)
{
    PyObject_ClearManagedDict(self);
    return 0;
}

static void
num_dealloc(PyObject *self)
{
    PyTypeObject *tp = Py_TYPE(self);
    PyObject_GC_UnTrack(self);
    PyObject_ClearManagedDict(self);
    tp->tp_free(self);
    Py_DECREF(tp);
}

static PyType_Slot num_slots[] = {
    {Py_tp_traverse, num_traverse},
    {Py_tp_clear, num_clear},
    {Py_tp_dealloc, num_dealloc},
    {Py_tp_repr, num_repr},
    {Py_tp_hash, num_hash},
    {Py_tp_call, num_call},
    {Py_tp_richcompare, num_richcompare},
    {Py_tp_iter, PyObject_SelfIter},
    {Py_tp_iternext, num_iternext},
    {Py_tp_descr_get, num_descr_get},
    {Py_tp_init, num_init},
    {Py_tp_getset, num_getset},
    {Py_nb_add, num_add},
    {Py_nb_subtract, num_sub},
    {Py_nb_power, num_pow},
    {Py_nb_negative, num_null_result},
    {Py_sq_length, num_length},
    {Py_sq_item, num_item},
    {Py_mp_ass_subscript, num_ass_subscript},
    {0, NULL},
};

static PyType_Spec num_spec = {
    "w4_slots.Num",
    sizeof(NumObject),
    0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_MANAGED_DICT | Py_TPFLAGS_HAVE_GC,
    num_slots,
};

/* ---- reverse direction: C calls the slots of any object ------------------------------ */

static PyObject *
result_or_null(PyObject *result)
{
    if (result == NULL && !PyErr_Occurred()) {
        return PyUnicode_FromString("<NULL, no error>");
    }
    return result;
}

static PyObject *
slot_mask(PyObject *module, PyObject *object)
{
    PyTypeObject *tp = Py_TYPE(object);
    PyNumberMethods *nb = tp->tp_as_number;
    PySequenceMethods *sq = tp->tp_as_sequence;
    PyMappingMethods *mp = tp->tp_as_mapping;
    PyAsyncMethods *am = tp->tp_as_async;
    PyBufferProcs *bf = tp->tp_as_buffer;
    char buffer[64];
    int n = 0;
#define FLAG(cond) buffer[n++] = (cond) ? '1' : '0'
    FLAG(tp->tp_repr != NULL);
    FLAG(tp->tp_hash != NULL && tp->tp_hash != PyObject_HashNotImplemented);
    FLAG(tp->tp_call != NULL);
    FLAG(tp->tp_iter != NULL);
    FLAG(tp->tp_iternext != NULL);
    FLAG(tp->tp_descr_get != NULL);
    FLAG(tp->tp_descr_set != NULL);
    buffer[n++] = ' ';
    FLAG(nb && nb->nb_add);
    FLAG(nb && nb->nb_multiply);
    FLAG(nb && nb->nb_bool);
    FLAG(nb && nb->nb_index);
    FLAG(nb && nb->nb_inplace_add);
    buffer[n++] = ' ';
    FLAG(sq && sq->sq_length);
    FLAG(sq && sq->sq_concat);
    FLAG(sq && sq->sq_repeat);
    FLAG(sq && sq->sq_item);
    FLAG(sq && sq->sq_contains);
    buffer[n++] = ' ';
    FLAG(mp && mp->mp_length);
    FLAG(mp && mp->mp_subscript);
    FLAG(mp && mp->mp_ass_subscript);
    buffer[n++] = ' ';
    FLAG(am && am->am_await);
    FLAG(bf && bf->bf_getbuffer);
    FLAG(bf && bf->bf_releasebuffer);
#undef FLAG
    return PyUnicode_FromStringAndSize(buffer, n);
}

static PyObject *
call_nb_add(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    PyNumberMethods *nb = Py_TYPE(a)->tp_as_number;
    if (nb == NULL || nb->nb_add == NULL) {
        return PyUnicode_FromString("<no nb_add>");
    }
    return result_or_null(nb->nb_add(a, b));
}

static PyObject *
call_nb_power(PyObject *module, PyObject *args)
{
    PyObject *a, *b, *c;
    if (!PyArg_ParseTuple(args, "OOO", &a, &b, &c)) {
        return NULL;
    }
    PyNumberMethods *nb = Py_TYPE(a)->tp_as_number;
    if (nb == NULL || nb->nb_power == NULL) {
        return PyUnicode_FromString("<no nb_power>");
    }
    return result_or_null(nb->nb_power(a, b, c));
}

static PyObject *
call_richcompare(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    int op;
    if (!PyArg_ParseTuple(args, "OOi", &a, &b, &op)) {
        return NULL;
    }
    richcmpfunc f = Py_TYPE(a)->tp_richcompare;
    if (f == NULL) {
        return PyUnicode_FromString("<no tp_richcompare>");
    }
    return result_or_null(f(a, b, op));
}

static PyObject *
call_hash(PyObject *module, PyObject *object)
{
    Py_hash_t hash = Py_TYPE(object)->tp_hash(object);
    if (hash == -1 && PyErr_Occurred()) {
        return NULL;
    }
    return PyLong_FromSsize_t(hash);
}

static PyObject *
call_repr(PyObject *module, PyObject *object)
{
    return result_or_null(Py_TYPE(object)->tp_repr(object));
}

static PyObject *
call_sq_item(PyObject *module, PyObject *args)
{
    PyObject *object;
    Py_ssize_t index;
    if (!PyArg_ParseTuple(args, "On", &object, &index)) {
        return NULL;
    }
    PySequenceMethods *sq = Py_TYPE(object)->tp_as_sequence;
    if (sq == NULL || sq->sq_item == NULL) {
        return PyUnicode_FromString("<no sq_item>");
    }
    return result_or_null(sq->sq_item(object, index));
}

static PyObject *
call_sq_length(PyObject *module, PyObject *object)
{
    PySequenceMethods *sq = Py_TYPE(object)->tp_as_sequence;
    if (sq == NULL || sq->sq_length == NULL) {
        return PyUnicode_FromString("<no sq_length>");
    }
    Py_ssize_t length = sq->sq_length(object);
    if (length < 0) {
        return NULL;
    }
    return PyLong_FromSsize_t(length);
}

static PyObject *
call_mp_subscript(PyObject *module, PyObject *args)
{
    PyObject *object, *key;
    if (!PyArg_ParseTuple(args, "OO", &object, &key)) {
        return NULL;
    }
    PyMappingMethods *mp = Py_TYPE(object)->tp_as_mapping;
    if (mp == NULL || mp->mp_subscript == NULL) {
        return PyUnicode_FromString("<no mp_subscript>");
    }
    return result_or_null(mp->mp_subscript(object, key));
}

static PyObject *
call_mp_ass(PyObject *module, PyObject *args)
{
    PyObject *object, *key, *value = NULL;
    if (!PyArg_ParseTuple(args, "OO|O", &object, &key, &value)) {
        return NULL;
    }
    PyMappingMethods *mp = Py_TYPE(object)->tp_as_mapping;
    if (mp == NULL || mp->mp_ass_subscript == NULL) {
        return PyUnicode_FromString("<no mp_ass_subscript>");
    }
    if (mp->mp_ass_subscript(object, key, value) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
call_iternext(PyObject *module, PyObject *object)
{
    iternextfunc f = Py_TYPE(object)->tp_iternext;
    if (f == NULL) {
        return PyUnicode_FromString("<no tp_iternext>");
    }
    PyObject *item = f(object);
    if (item == NULL) {
        if (!PyErr_Occurred()) {
            return PyUnicode_FromString("<exhausted>");
        }
        if (PyErr_ExceptionMatches(PyExc_StopIteration)) {
            PyErr_Clear();
            return PyUnicode_FromString("<StopIteration>");
        }
        return NULL;
    }
    return item;
}

static PyObject *
call_tp_call(PyObject *module, PyObject *args)
{
    PyObject *object, *call_args, *kwargs = NULL;
    if (!PyArg_ParseTuple(args, "OO!|O!", &object, &PyTuple_Type, &call_args, &PyDict_Type, &kwargs)) {
        return NULL;
    }
    ternaryfunc f = Py_TYPE(object)->tp_call;
    if (f == NULL) {
        return PyUnicode_FromString("<no tp_call>");
    }
    return result_or_null(f(object, call_args, kwargs));
}

static PyObject *
call_getattro(PyObject *module, PyObject *args)
{
    PyObject *object, *name;
    if (!PyArg_ParseTuple(args, "OU", &object, &name)) {
        return NULL;
    }
    return result_or_null(Py_TYPE(object)->tp_getattro(object, name));
}

static PyObject *
call_setattro(PyObject *module, PyObject *args)
{
    PyObject *object, *name, *value = NULL;
    if (!PyArg_ParseTuple(args, "OU|O", &object, &name, &value)) {
        return NULL;
    }
    if (Py_TYPE(object)->tp_setattro(object, name, value) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
call_nb_bool(PyObject *module, PyObject *object)
{
    PyNumberMethods *nb = Py_TYPE(object)->tp_as_number;
    if (nb == NULL || nb->nb_bool == NULL) {
        return PyUnicode_FromString("<no nb_bool>");
    }
    int result = nb->nb_bool(object);
    if (result < 0) {
        return NULL;
    }
    return PyBool_FromLong(result);
}

static PyObject *
call_descr_get(PyObject *module, PyObject *args)
{
    PyObject *object, *instance, *owner;
    if (!PyArg_ParseTuple(args, "OOO", &object, &instance, &owner)) {
        return NULL;
    }
    descrgetfunc f = Py_TYPE(object)->tp_descr_get;
    if (f == NULL) {
        return PyUnicode_FromString("<no tp_descr_get>");
    }
    return result_or_null(f(object, instance == Py_None ? NULL : instance, owner == Py_None ? NULL : owner));
}

/* Slots of explicit builtin types called on other objects. */
static PyObject *
float_richcompare(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    int op;
    if (!PyArg_ParseTuple(args, "OOi", &a, &b, &op)) {
        return NULL;
    }
    return result_or_null(PyFloat_Type.tp_richcompare(a, b, op));
}

static PyObject *
long_add(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    return result_or_null(PyLong_Type.tp_as_number->nb_add(a, b));
}

static PyObject *
float_sub(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    return result_or_null(PyFloat_Type.tp_as_number->nb_subtract(a, b));
}

static PyObject *
list_item(PyObject *module, PyObject *args)
{
    PyObject *object;
    Py_ssize_t index;
    if (!PyArg_ParseTuple(args, "On", &object, &index)) {
        return NULL;
    }
    return result_or_null(PyList_Type.tp_as_sequence->sq_item(object, index));
}

static PyObject *
object_new(PyObject *module, PyObject *type)
{
    if (!PyType_Check(type)) {
        PyErr_SetString(PyExc_TypeError, "expected a type");
        return NULL;
    }
    PyObject *empty = PyTuple_New(0);
    if (empty == NULL) {
        return NULL;
    }
    PyObject *result = PyBaseObject_Type.tp_new((PyTypeObject *)type, empty, NULL);
    Py_DECREF(empty);
    return result;
}

static PyObject *
same_slots(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "O!O!", &PyType_Type, &a, &PyType_Type, &b)) {
        return NULL;
    }
    PyTypeObject *x = (PyTypeObject *)a, *y = (PyTypeObject *)b;
    return Py_BuildValue(
        "(OOOO)",
        x->tp_richcompare == y->tp_richcompare ? Py_True : Py_False,
        x->tp_hash == y->tp_hash ? Py_True : Py_False,
        (x->tp_as_number ? x->tp_as_number->nb_add : NULL)
                == (y->tp_as_number ? y->tp_as_number->nb_add : NULL)
            ? Py_True : Py_False,
        x->tp_getattro == y->tp_getattro ? Py_True : Py_False);
}

static PyObject *
generic_attr(PyObject *module, PyObject *type)
{
    if (!PyType_Check(type)) {
        PyErr_SetString(PyExc_TypeError, "expected a type");
        return NULL;
    }
    PyTypeObject *tp = (PyTypeObject *)type;
    return Py_BuildValue(
        "(OO)",
        tp->tp_getattro == PyObject_GenericGetAttr ? Py_True : Py_False,
        tp->tp_setattro == PyObject_GenericSetAttr ? Py_True : Py_False);
}

static PyMethodDef methods[] = {
    {"slot_mask", slot_mask, METH_O, NULL},
    {"call_nb_add", call_nb_add, METH_VARARGS, NULL},
    {"call_nb_power", call_nb_power, METH_VARARGS, NULL},
    {"call_richcompare", call_richcompare, METH_VARARGS, NULL},
    {"call_hash", call_hash, METH_O, NULL},
    {"call_repr", call_repr, METH_O, NULL},
    {"call_sq_item", call_sq_item, METH_VARARGS, NULL},
    {"call_sq_length", call_sq_length, METH_O, NULL},
    {"call_mp_subscript", call_mp_subscript, METH_VARARGS, NULL},
    {"call_mp_ass", call_mp_ass, METH_VARARGS, NULL},
    {"call_iternext", call_iternext, METH_O, NULL},
    {"call_tp_call", call_tp_call, METH_VARARGS, NULL},
    {"call_getattro", call_getattro, METH_VARARGS, NULL},
    {"call_setattro", call_setattro, METH_VARARGS, NULL},
    {"call_nb_bool", call_nb_bool, METH_O, NULL},
    {"call_descr_get", call_descr_get, METH_VARARGS, NULL},
    {"float_richcompare", float_richcompare, METH_VARARGS, NULL},
    {"long_add", long_add, METH_VARARGS, NULL},
    {"float_sub", float_sub, METH_VARARGS, NULL},
    {"list_item", list_item, METH_VARARGS, NULL},
    {"object_new", object_new, METH_O, NULL},
    {"same_slots", same_slots, METH_VARARGS, NULL},
    {"generic_attr", generic_attr, METH_O, NULL},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    PyObject *num = PyType_FromModuleAndSpec(module, &num_spec, NULL);
    if (num == NULL) {
        return -1;
    }
    return PyModule_Add(module, "Num", num);
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, exec_module},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "w4_slots", NULL, 0, methods, module_slots,
};

PyMODINIT_FUNC
PyInit_w4_slots(void)
{
    return PyModuleDef_Init(&module_def);
}
