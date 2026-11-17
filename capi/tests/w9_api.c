/* Thin wrappers over the object/abstract/slice C API (contract area W9) so run scripts can call
   each function with arbitrary arguments.  The module attribute NULL stands for a NULL
   argument.  Object results are returned as is; int and Py_ssize_t results are returned as ints
   (an exception propagates); the anomalies "NULL without an exception" and "a result with an
   exception set" are reported as strings so the scripts print them. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stdio.h>

static PyObject *null_sentinel = NULL;

static PyObject *
A(PyObject *o)
{
    return o == null_sentinel ? NULL : o;
}

static PyObject *
obj_result(PyObject *r)
{
    if (r == NULL) {
        if (!PyErr_Occurred()) {
            return PyUnicode_FromString("<NULL without exception>");
        }
        return NULL;
    }
    if (PyErr_Occurred()) {
        PyErr_Clear();
        Py_DECREF(r);
        return PyUnicode_FromString("<result with exception set>");
    }
    return r;
}

static PyObject *
int_result(long long rc)
{
    if (PyErr_Occurred()) {
        if (rc != -1) {
            PyErr_Clear();
            return PyUnicode_FromFormat("<rc %lld with exception set>", rc);
        }
        return NULL;
    }
    return PyLong_FromLongLong(rc);
}

/* (rc, object or None) for the int-plus-out-parameter functions; the out parameter must be
   NULL when rc is not 1. */
static PyObject *
pair_result(int rc, PyObject *out)
{
    if (rc < 0 && !PyErr_Occurred()) {
        Py_XDECREF(out);
        return PyUnicode_FromString("<rc -1 without exception>");
    }
    if (rc < 0) {
        if (out != NULL) {
            Py_DECREF(out);
            PyErr_Clear();
            return PyUnicode_FromString("<out set on error>");
        }
        return NULL;
    }
    if (PyErr_Occurred()) {
        PyErr_Clear();
        Py_XDECREF(out);
        return PyUnicode_FromString("<rc with exception set>");
    }
    if (rc == 0 && out != NULL) {
        Py_DECREF(out);
        return PyUnicode_FromString("<out set for rc 0>");
    }
    if (out == NULL) {
        return Py_BuildValue("(iO)", rc, Py_None);
    }
    return Py_BuildValue("(iN)", rc, out);
}

#define OBJ1(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; \
        if (!PyArg_ParseTuple(args, "O", &a)) return NULL; \
        a = A(a); \
        return obj_result(expr); \
    }
#define OBJ2(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b; \
        if (!PyArg_ParseTuple(args, "OO", &a, &b)) return NULL; \
        a = A(a); b = A(b); \
        return obj_result(expr); \
    }
#define OBJ3(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b, *c; \
        if (!PyArg_ParseTuple(args, "OOO", &a, &b, &c)) return NULL; \
        a = A(a); b = A(b); c = A(c); \
        return obj_result(expr); \
    }
#define OBJS(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; const char *s; \
        if (!PyArg_ParseTuple(args, "Oz", &a, &s)) return NULL; \
        a = A(a); \
        return obj_result(expr); \
    }
#define OBJN(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; Py_ssize_t n; \
        if (!PyArg_ParseTuple(args, "On", &a, &n)) return NULL; \
        a = A(a); \
        return obj_result(expr); \
    }
#define OBJNN(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; Py_ssize_t n, k; \
        if (!PyArg_ParseTuple(args, "Onn", &a, &n, &k)) return NULL; \
        a = A(a); \
        return obj_result(expr); \
    }
#define INT1(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; \
        if (!PyArg_ParseTuple(args, "O", &a)) return NULL; \
        a = A(a); \
        return int_result((long long)(expr)); \
    }
#define INT2(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b; \
        if (!PyArg_ParseTuple(args, "OO", &a, &b)) return NULL; \
        a = A(a); b = A(b); \
        return int_result((long long)(expr)); \
    }
#define INT3(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b, *c; \
        if (!PyArg_ParseTuple(args, "OOO", &a, &b, &c)) return NULL; \
        a = A(a); b = A(b); c = A(c); \
        return int_result((long long)(expr)); \
    }
#define INTS(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; const char *s; \
        if (!PyArg_ParseTuple(args, "Oz", &a, &s)) return NULL; \
        a = A(a); \
        return int_result((long long)(expr)); \
    }
#define INTSO(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b; const char *s; \
        if (!PyArg_ParseTuple(args, "OzO", &a, &s, &b)) return NULL; \
        a = A(a); b = A(b); \
        return int_result((long long)(expr)); \
    }
#define INTN(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; Py_ssize_t n; \
        if (!PyArg_ParseTuple(args, "On", &a, &n)) return NULL; \
        a = A(a); \
        return int_result((long long)(expr)); \
    }
#define INTNO(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b; Py_ssize_t n; \
        if (!PyArg_ParseTuple(args, "OnO", &a, &n, &b)) return NULL; \
        a = A(a); b = A(b); \
        return int_result((long long)(expr)); \
    }
#define INTNN(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a; Py_ssize_t n, k; \
        if (!PyArg_ParseTuple(args, "Onn", &a, &n, &k)) return NULL; \
        a = A(a); \
        return int_result((long long)(expr)); \
    }
#define INTNNO(name, expr) \
    static PyObject *name(PyObject *m, PyObject *args) { \
        PyObject *a, *b; Py_ssize_t n, k; \
        if (!PyArg_ParseTuple(args, "OnnO", &a, &n, &k, &b)) return NULL; \
        a = A(a); b = A(b); \
        return int_result((long long)(expr)); \
    }

/* object.h: attributes */
OBJ2(getattr_, PyObject_GetAttr(a, b))
OBJS(getattr_s, PyObject_GetAttrString(a, s))
INT3(setattr_, PyObject_SetAttr(a, b, c))
static PyObject *
setattr_s(PyObject *m, PyObject *args)
{
    PyObject *a, *b;
    const char *s;
    if (!PyArg_ParseTuple(args, "OzO", &a, &s, &b)) {
        return NULL;
    }
    return int_result(PyObject_SetAttrString(A(a), s, A(b)));
}
INT2(delattr_, PyObject_DelAttr(a, b))
INTS(delattr_s, PyObject_DelAttrString(a, s))
INT2(hasattr_, PyObject_HasAttr(a, b))
INTS(hasattr_s, PyObject_HasAttrString(a, s))
INT2(hasattr_we, PyObject_HasAttrWithError(a, b))
INTS(hasattr_s_we, PyObject_HasAttrStringWithError(a, s))
OBJ2(generic_getattr, PyObject_GenericGetAttr(a, b))
INT3(generic_setattr, PyObject_GenericSetAttr(a, b, c))

static PyObject *
getoptattr(PyObject *m, PyObject *args)
{
    PyObject *a, *b, *out = Py_True;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    int rc = PyObject_GetOptionalAttr(A(a), A(b), &out);
    return pair_result(rc, out);
}

static PyObject *
getoptattr_s(PyObject *m, PyObject *args)
{
    PyObject *a, *out = Py_True;
    const char *s;
    if (!PyArg_ParseTuple(args, "Oz", &a, &s)) {
        return NULL;
    }
    int rc = PyObject_GetOptionalAttrString(A(a), s, &out);
    return pair_result(rc, out);
}

/* comparison, hashing, conversions */
static PyObject *
richcmp(PyObject *m, PyObject *args)
{
    PyObject *a, *b;
    int op;
    if (!PyArg_ParseTuple(args, "OOi", &a, &b, &op)) {
        return NULL;
    }
    return obj_result(PyObject_RichCompare(A(a), A(b), op));
}

static PyObject *
richcmp_bool(PyObject *m, PyObject *args)
{
    PyObject *a, *b;
    int op;
    if (!PyArg_ParseTuple(args, "OOi", &a, &b, &op)) {
        return NULL;
    }
    return int_result(PyObject_RichCompareBool(A(a), A(b), op));
}

INT1(hash_, PyObject_Hash(a))
INT1(hash_ni, PyObject_HashNotImplemented(a))
OBJ1(repr_, PyObject_Repr(a))
OBJ1(str_, PyObject_Str(a))
OBJ1(ascii_, PyObject_ASCII(a))
OBJ1(bytes_, PyObject_Bytes(a))
OBJ2(format_, PyObject_Format(a, b))
INT1(istrue, PyObject_IsTrue(a))
INT1(not_, PyObject_Not(a))
OBJ1(type_, PyObject_Type(a))
INT2(isinstance_, PyObject_IsInstance(a, b))
INT2(issubclass_, PyObject_IsSubclass(a, b))
OBJ1(dir_, PyObject_Dir(a))
INT1(asfd, PyObject_AsFileDescriptor(a))
OBJ1(selfiter, PyObject_SelfIter(a))

static PyObject *
print_(PyObject *m, PyObject *args)
{
    PyObject *a;
    int flags;
    if (!PyArg_ParseTuple(args, "Oi", &a, &flags)) {
        return NULL;
    }
    int rc = PyObject_Print(A(a), stdout, flags);
    fputc('\n', stdout);
    fflush(stdout);
    return int_result(rc);
}

/* iteration */
OBJ1(getiter, PyObject_GetIter(a))
OBJ1(getaiter, PyObject_GetAIter(a))
INT1(iter_check, PyIter_Check(a))
INT1(aiter_check, PyAIter_Check(a))

static PyObject *
iter_next(PyObject *m, PyObject *args)
{
    PyObject *a;
    if (!PyArg_ParseTuple(args, "O", &a)) {
        return NULL;
    }
    PyObject *item = PyIter_Next(A(a));
    if (item == NULL && !PyErr_Occurred()) {
        return PyUnicode_FromString("<exhausted>");
    }
    return obj_result(item);
}

static PyObject *
iter_nextitem(PyObject *m, PyObject *args)
{
    PyObject *a, *out = Py_True;
    if (!PyArg_ParseTuple(args, "O", &a)) {
        return NULL;
    }
    int rc = PyIter_NextItem(A(a), &out);
    return pair_result(rc, out);
}

static PyObject *
iter_send(PyObject *m, PyObject *args)
{
    PyObject *a, *b, *out = Py_True;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    PySendResult rc = PyIter_Send(A(a), A(b), &out);
    if (rc == PYGEN_ERROR) {
        if (out != NULL) {
            PyErr_Clear();
            return PyUnicode_FromString("<out set on error>");
        }
        return obj_result(NULL);
    }
    if (out == NULL) {
        return PyUnicode_FromString("<NULL result>");
    }
    return Py_BuildValue("(sN)", rc == PYGEN_NEXT ? "next" : "return", out);
}

OBJ1(seqiter_new, PySeqIter_New(a))
OBJ2(calliter_new, PyCallIter_New(a, b))

/* lengths and items */
INT1(size_, PyObject_Size(a))
INT1(length_, PyObject_Length(a))
INTN(length_hint, PyObject_LengthHint(a, n))
OBJ2(getitem_, PyObject_GetItem(a, b))
INT3(setitem_, PyObject_SetItem(a, b, c))
INT2(delitem_, PyObject_DelItem(a, b))
INTS(delitem_s, PyObject_DelItemString(a, s))

/* sequences */
INT1(seq_check, PySequence_Check(a))
INT1(seq_size, PySequence_Size(a))
INT1(seq_length, PySequence_Length(a))
OBJ2(seq_concat, PySequence_Concat(a, b))
OBJN(seq_repeat, PySequence_Repeat(a, n))
OBJ2(seq_iconcat, PySequence_InPlaceConcat(a, b))
OBJN(seq_irepeat, PySequence_InPlaceRepeat(a, n))
OBJN(seq_getitem, PySequence_GetItem(a, n))
OBJNN(seq_getslice, PySequence_GetSlice(a, n, k))
INTNO(seq_setitem, PySequence_SetItem(a, n, b))
INTN(seq_delitem, PySequence_DelItem(a, n))
INTNNO(seq_setslice, PySequence_SetSlice(a, n, k, b))
INTNN(seq_delslice, PySequence_DelSlice(a, n, k))
OBJ1(seq_tuple, PySequence_Tuple(a))
OBJ1(seq_list, PySequence_List(a))
INT2(seq_count, PySequence_Count(a, b))
INT2(seq_contains, PySequence_Contains(a, b))
INT2(seq_in, PySequence_In(a, b))
INT2(seq_index, PySequence_Index(a, b))

/* PySequence_Fast plus the macros over its result: (type name, size, items). */
static PyObject *
seq_fast(PyObject *m, PyObject *args)
{
    PyObject *a;
    const char *s;
    if (!PyArg_ParseTuple(args, "Oz", &a, &s)) {
        return NULL;
    }
    PyObject *fast = PySequence_Fast(A(a), s);
    if (fast == NULL) {
        return obj_result(NULL);
    }
    Py_ssize_t n = PySequence_Fast_GET_SIZE(fast);
    PyObject **items = PySequence_Fast_ITEMS(fast);
    PyObject *list = PyList_New(n);
    if (list == NULL) {
        Py_DECREF(fast);
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        if (items[i] != PySequence_Fast_GET_ITEM(fast, i)) {
            Py_DECREF(fast);
            Py_DECREF(list);
            return PyUnicode_FromString("<ITEMS and GET_ITEM disagree>");
        }
        PyList_SET_ITEM(list, i, Py_NewRef(items[i]));
    }
    PyObject *same = a == fast ? Py_True : Py_False;
    PyObject *result = Py_BuildValue("(snNO)", Py_TYPE(fast)->tp_name, n, list, same);
    Py_DECREF(fast);
    return result;
}

/* mappings */
INT1(map_check, PyMapping_Check(a))
INT1(map_size, PyMapping_Size(a))
INT1(map_length, PyMapping_Length(a))
INT2(map_haskey, PyMapping_HasKey(a, b))
INTS(map_haskey_s, PyMapping_HasKeyString(a, s))
INT2(map_haskey_we, PyMapping_HasKeyWithError(a, b))
INTS(map_haskey_s_we, PyMapping_HasKeyStringWithError(a, s))
OBJ1(map_keys, PyMapping_Keys(a))
OBJ1(map_values, PyMapping_Values(a))
OBJ1(map_items, PyMapping_Items(a))
OBJS(map_getitem_s, PyMapping_GetItemString(a, s))
INTSO(map_setitem_s, PyMapping_SetItemString(a, s, b))

static PyObject *
map_getoptitem(PyObject *m, PyObject *args)
{
    PyObject *a, *b, *out = Py_True;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    int rc = PyMapping_GetOptionalItem(A(a), A(b), &out);
    return pair_result(rc, out);
}

static PyObject *
map_getoptitem_s(PyObject *m, PyObject *args)
{
    PyObject *a, *out = Py_True;
    const char *s;
    if (!PyArg_ParseTuple(args, "Oz", &a, &s)) {
        return NULL;
    }
    int rc = PyMapping_GetOptionalItemString(A(a), s, &out);
    return pair_result(rc, out);
}

/* slices */
OBJ3(slice_new, PySlice_New(a, b, c))

static PyObject *
slice_getindices(PyObject *m, PyObject *args)
{
    PyObject *a;
    Py_ssize_t length, start = -77, stop = -77, step = -77;
    if (!PyArg_ParseTuple(args, "On", &a, &length)) {
        return NULL;
    }
    int rc = PySlice_GetIndices(A(a), length, &start, &stop, &step);
    if (rc < 0 && PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(innn)", rc, start, stop, step);
}

static PyObject *
slice_getindicesex(PyObject *m, PyObject *args)
{
    PyObject *a;
    Py_ssize_t length, start = -77, stop = -77, step = -77, n = -77;
    if (!PyArg_ParseTuple(args, "On", &a, &length)) {
        return NULL;
    }
    int rc = PySlice_GetIndicesEx(A(a), length, &start, &stop, &step, &n);
    if (rc < 0) {
        return obj_result(NULL);
    }
    return Py_BuildValue("(nnnn)", start, stop, step, n);
}

static PyObject *
slice_unpack(PyObject *m, PyObject *args)
{
    PyObject *a;
    Py_ssize_t start = -77, stop = -77, step = -77;
    if (!PyArg_ParseTuple(args, "O", &a)) {
        return NULL;
    }
    int rc = PySlice_Unpack(A(a), &start, &stop, &step);
    if (rc < 0) {
        return obj_result(NULL);
    }
    return Py_BuildValue("(nnn)", start, stop, step);
}

static PyObject *
slice_adjust(PyObject *m, PyObject *args)
{
    Py_ssize_t length, start, stop, step;
    if (!PyArg_ParseTuple(args, "nnnn", &length, &start, &stop, &step)) {
        return NULL;
    }
    Py_ssize_t n = PySlice_AdjustIndices(length, &start, &stop, step);
    return Py_BuildValue("(nnn)", start, stop, n);
}

/* PySliceObject fields of a slice created by Python code. */
static PyObject *
slice_fields(PyObject *m, PyObject *a)
{
    if (!PySlice_Check(a)) {
        PyErr_SetString(PyExc_TypeError, "not a slice");
        return NULL;
    }
    PySliceObject *s = (PySliceObject *)a;
    return Py_BuildValue("(OOO)", s->start, s->stop, s->step);
}

static PyObject *
type_names(PyObject *m, PyObject *Py_UNUSED(ignored))
{
    return Py_BuildValue("(sss)", PySlice_Type.tp_name, PyEllipsis_Type.tp_name,
                         Py_TYPE(Py_Ellipsis)->tp_name);
}

OBJ2(generic_alias, Py_GenericAlias(a, b))

/* Py_ReprEnter / Py_ReprLeave: enter twice, leave, enter again. */
static PyObject *
repr_enter_leave(PyObject *m, PyObject *a)
{
    int first = Py_ReprEnter(a);
    int second = Py_ReprEnter(a);
    Py_ReprLeave(a);
    int third = Py_ReprEnter(a);
    Py_ReprLeave(a);
    return Py_BuildValue("(iii)", first, second, third);
}

/* Borrowed and owned results kept across a collection. */
static PyObject *
attr_survives(PyObject *m, PyObject *args)
{
    PyObject *obj, *name;
    if (!PyArg_ParseTuple(args, "OO", &obj, &name)) {
        return NULL;
    }
    PyObject *value = PyObject_GetAttr(obj, name);
    if (value == NULL) {
        return NULL;
    }
    PyObject *gc = PyImport_ImportModule("gc");
    if (gc == NULL) {
        Py_DECREF(value);
        return NULL;
    }
    PyObject *r = PyObject_CallMethod(gc, "collect", NULL);
    Py_DECREF(gc);
    Py_XDECREF(r);
    PyObject *text = PyObject_Repr(value);
    Py_DECREF(value);
    return text;
}

/* C-defined types: the abstract API calls their slots directly. */

static Py_ssize_t
seqonly_length(PyObject *self)
{
    return 3;
}

static PyObject *
seqonly_item(PyObject *self, Py_ssize_t i)
{
    if (i < 0 || i >= 3) {
        PyErr_Format(PyExc_IndexError, "SeqOnly index %zd out of range", i);
        return NULL;
    }
    return PyLong_FromSsize_t(i * 100);
}

static int
seqonly_ass_item(PyObject *self, Py_ssize_t i, PyObject *value)
{
    printf("  SeqOnly sq_ass_item %zd %s\n", i, value == NULL ? "delete" : "store");
    fflush(stdout);
    return 0;
}

static int
seqonly_contains(PyObject *self, PyObject *value)
{
    return PyLong_Check(value) && PyLong_AsLong(value) == 100;
}

static PySequenceMethods seqonly_as_sequence = {
    .sq_length = seqonly_length,
    .sq_item = seqonly_item,
    .sq_ass_item = seqonly_ass_item,
    .sq_contains = seqonly_contains,
};

static PyTypeObject SeqOnly_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w9_api.SeqOnly",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_as_sequence = &seqonly_as_sequence,
    .tp_new = PyType_GenericNew,
};

static Py_ssize_t
maponly_length(PyObject *self)
{
    return 2;
}

static PyObject *
maponly_subscript(PyObject *self, PyObject *key)
{
    return PyUnicode_FromFormat("mapped:%R", key);
}

static int
maponly_ass_subscript(PyObject *self, PyObject *key, PyObject *value)
{
    PyObject *text = PyObject_Repr(key);
    if (text == NULL) {
        return -1;
    }
    printf("  MapOnly mp_ass_subscript %s %s\n", PyUnicode_AsUTF8(text),
           value == NULL ? "delete" : "store");
    fflush(stdout);
    Py_DECREF(text);
    return 0;
}

static PyMappingMethods maponly_as_mapping = {
    .mp_length = maponly_length,
    .mp_subscript = maponly_subscript,
    .mp_ass_subscript = maponly_ass_subscript,
};

static PyTypeObject MapOnly_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w9_api.MapOnly",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_as_mapping = &maponly_as_mapping,
    .tp_new = PyType_GenericNew,
};

typedef struct {
    PyObject_HEAD
    long next;
} CounterObject;

static PyObject *
counter_iternext(PyObject *self)
{
    CounterObject *counter = (CounterObject *)self;
    if (counter->next >= 3) {
        return NULL;
    }
    return PyLong_FromLong(counter->next++);
}

static PyTypeObject Counter_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w9_api.Counter",
    .tp_basicsize = sizeof(CounterObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_iter = PyObject_SelfIter,
    .tp_iternext = counter_iternext,
    .tp_new = PyType_GenericNew,
};

static PyMethodDef methods[] = {
    {"getattr", getattr_, METH_VARARGS, NULL},
    {"getattr_s", getattr_s, METH_VARARGS, NULL},
    {"getoptattr", getoptattr, METH_VARARGS, NULL},
    {"getoptattr_s", getoptattr_s, METH_VARARGS, NULL},
    {"setattr", setattr_, METH_VARARGS, NULL},
    {"setattr_s", setattr_s, METH_VARARGS, NULL},
    {"delattr", delattr_, METH_VARARGS, NULL},
    {"delattr_s", delattr_s, METH_VARARGS, NULL},
    {"hasattr", hasattr_, METH_VARARGS, NULL},
    {"hasattr_s", hasattr_s, METH_VARARGS, NULL},
    {"hasattr_we", hasattr_we, METH_VARARGS, NULL},
    {"hasattr_s_we", hasattr_s_we, METH_VARARGS, NULL},
    {"generic_getattr", generic_getattr, METH_VARARGS, NULL},
    {"generic_setattr", generic_setattr, METH_VARARGS, NULL},
    {"richcmp", richcmp, METH_VARARGS, NULL},
    {"richcmp_bool", richcmp_bool, METH_VARARGS, NULL},
    {"hash", hash_, METH_VARARGS, NULL},
    {"hash_ni", hash_ni, METH_VARARGS, NULL},
    {"repr", repr_, METH_VARARGS, NULL},
    {"str", str_, METH_VARARGS, NULL},
    {"ascii", ascii_, METH_VARARGS, NULL},
    {"bytes", bytes_, METH_VARARGS, NULL},
    {"format", format_, METH_VARARGS, NULL},
    {"istrue", istrue, METH_VARARGS, NULL},
    {"not_", not_, METH_VARARGS, NULL},
    {"type", type_, METH_VARARGS, NULL},
    {"isinstance", isinstance_, METH_VARARGS, NULL},
    {"issubclass", issubclass_, METH_VARARGS, NULL},
    {"dir", dir_, METH_VARARGS, NULL},
    {"print", print_, METH_VARARGS, NULL},
    {"asfd", asfd, METH_VARARGS, NULL},
    {"selfiter", selfiter, METH_VARARGS, NULL},
    {"getiter", getiter, METH_VARARGS, NULL},
    {"getaiter", getaiter, METH_VARARGS, NULL},
    {"iter_check", iter_check, METH_VARARGS, NULL},
    {"aiter_check", aiter_check, METH_VARARGS, NULL},
    {"iter_next", iter_next, METH_VARARGS, NULL},
    {"iter_nextitem", iter_nextitem, METH_VARARGS, NULL},
    {"iter_send", iter_send, METH_VARARGS, NULL},
    {"seqiter_new", seqiter_new, METH_VARARGS, NULL},
    {"calliter_new", calliter_new, METH_VARARGS, NULL},
    {"size", size_, METH_VARARGS, NULL},
    {"length", length_, METH_VARARGS, NULL},
    {"length_hint", length_hint, METH_VARARGS, NULL},
    {"getitem", getitem_, METH_VARARGS, NULL},
    {"setitem", setitem_, METH_VARARGS, NULL},
    {"delitem", delitem_, METH_VARARGS, NULL},
    {"delitem_s", delitem_s, METH_VARARGS, NULL},
    {"seq_check", seq_check, METH_VARARGS, NULL},
    {"seq_size", seq_size, METH_VARARGS, NULL},
    {"seq_length", seq_length, METH_VARARGS, NULL},
    {"seq_concat", seq_concat, METH_VARARGS, NULL},
    {"seq_repeat", seq_repeat, METH_VARARGS, NULL},
    {"seq_iconcat", seq_iconcat, METH_VARARGS, NULL},
    {"seq_irepeat", seq_irepeat, METH_VARARGS, NULL},
    {"seq_getitem", seq_getitem, METH_VARARGS, NULL},
    {"seq_getslice", seq_getslice, METH_VARARGS, NULL},
    {"seq_setitem", seq_setitem, METH_VARARGS, NULL},
    {"seq_delitem", seq_delitem, METH_VARARGS, NULL},
    {"seq_setslice", seq_setslice, METH_VARARGS, NULL},
    {"seq_delslice", seq_delslice, METH_VARARGS, NULL},
    {"seq_tuple", seq_tuple, METH_VARARGS, NULL},
    {"seq_list", seq_list, METH_VARARGS, NULL},
    {"seq_count", seq_count, METH_VARARGS, NULL},
    {"seq_contains", seq_contains, METH_VARARGS, NULL},
    {"seq_in", seq_in, METH_VARARGS, NULL},
    {"seq_index", seq_index, METH_VARARGS, NULL},
    {"seq_fast", seq_fast, METH_VARARGS, NULL},
    {"map_check", map_check, METH_VARARGS, NULL},
    {"map_size", map_size, METH_VARARGS, NULL},
    {"map_length", map_length, METH_VARARGS, NULL},
    {"map_haskey", map_haskey, METH_VARARGS, NULL},
    {"map_haskey_s", map_haskey_s, METH_VARARGS, NULL},
    {"map_haskey_we", map_haskey_we, METH_VARARGS, NULL},
    {"map_haskey_s_we", map_haskey_s_we, METH_VARARGS, NULL},
    {"map_keys", map_keys, METH_VARARGS, NULL},
    {"map_values", map_values, METH_VARARGS, NULL},
    {"map_items", map_items, METH_VARARGS, NULL},
    {"map_getitem_s", map_getitem_s, METH_VARARGS, NULL},
    {"map_setitem_s", map_setitem_s, METH_VARARGS, NULL},
    {"map_getoptitem", map_getoptitem, METH_VARARGS, NULL},
    {"map_getoptitem_s", map_getoptitem_s, METH_VARARGS, NULL},
    {"slice_new", slice_new, METH_VARARGS, NULL},
    {"slice_getindices", slice_getindices, METH_VARARGS, NULL},
    {"slice_getindicesex", slice_getindicesex, METH_VARARGS, NULL},
    {"slice_unpack", slice_unpack, METH_VARARGS, NULL},
    {"slice_adjust", slice_adjust, METH_VARARGS, NULL},
    {"slice_fields", slice_fields, METH_O, NULL},
    {"type_names", type_names, METH_NOARGS, NULL},
    {"generic_alias", generic_alias, METH_VARARGS, NULL},
    {"repr_enter_leave", repr_enter_leave, METH_O, NULL},
    {"attr_survives", attr_survives, METH_VARARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "w9_api", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w9_api(void)
{
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    null_sentinel = PyList_New(0);
    if (null_sentinel == NULL || PyModule_AddObjectRef(module, "NULL", null_sentinel) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    if (PyModule_AddType(module, &SeqOnly_Type) < 0 ||
        PyModule_AddType(module, &MapOnly_Type) < 0 ||
        PyModule_AddType(module, &Counter_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
