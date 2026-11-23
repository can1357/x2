/* The tuple, struct-sequence, list, dict, set and cell C API (contract area W11): thin
   wrappers so run scripts can call each function with arbitrary arguments, plus the
   borrowed-reference patterns CPython code relies on (borrowed items used after the caller
   released its own reference, across collections).  The module attribute NULL stands for a
   NULL argument.  Results with an exception set, or NULL without one, are reported as
   strings. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stdio.h>
#include <string.h>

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

/* A borrowed result: a new reference for Python, or the anomaly strings. */
static PyObject *
borrowed_result(PyObject *r)
{
    if (r == NULL) {
        if (!PyErr_Occurred()) {
            return PyUnicode_FromString("<NULL>");
        }
        return NULL;
    }
    if (PyErr_Occurred()) {
        PyErr_Clear();
        return PyUnicode_FromString("<result with exception set>");
    }
    return Py_NewRef(r);
}

static PyObject *
int_result(long long rc)
{
    if (PyErr_Occurred()) {
        if (rc != -1) {
            PyErr_Clear();
            return PyUnicode_FromFormat("<%lld with exception set>", rc);
        }
        return NULL;
    }
    if (rc == -1) {
        return PyUnicode_FromString("<-1 without exception>");
    }
    return PyLong_FromLongLong(rc);
}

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

static int
collect_quietly(void)
{
    PyObject *r = collect();
    if (r == NULL) {
        return -1;
    }
    Py_DECREF(r);
    return 0;
}

/* ---- tuples ------------------------------------------------------------------------ */

static PyObject *
tuple_new_filled(PyObject *m, PyObject *args)
{
    Py_ssize_t n;
    PyObject *item;
    if (!PyArg_ParseTuple(args, "nO", &n, &item)) {
        return NULL;
    }
    PyObject *t = PyTuple_New(n);
    if (t == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyTuple_SET_ITEM(t, i, Py_NewRef(item));
    }
    return t;
}

static PyObject *
tuple_new_null(PyObject *m, PyObject *arg)
{
    /* PyTuple_New(n): size, and whether every item is NULL. */
    Py_ssize_t n = PyLong_AsSsize_t(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *t = PyTuple_New(n);
    if (t == NULL) {
        return obj_result(NULL);
    }
    int all_null = 1;
    for (Py_ssize_t i = 0; i < PyTuple_GET_SIZE(t); i++) {
        if (PyTuple_GET_ITEM(t, i) != NULL) {
            all_null = 0;
        }
    }
    Py_ssize_t size = PyTuple_GET_SIZE(t);
    Py_DECREF(t);
    return Py_BuildValue("(ni)", size, all_null);
}

static PyObject *
tuple_size(PyObject *m, PyObject *arg)
{
    return int_result(PyTuple_Size(A(arg)));
}

static PyObject *
tuple_getitem(PyObject *m, PyObject *args)
{
    PyObject *t;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "On", &t, &i)) {
        return NULL;
    }
    return borrowed_result(PyTuple_GetItem(A(t), i));
}

static PyObject *
tuple_setitem_fresh(PyObject *m, PyObject *args)
{
    /* PyTuple_SetItem on a fresh copy of the tuple (or on the object itself when it is not a
       tuple); returns (rc, tuple). */
    PyObject *t, *v;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &t, &i, &v)) {
        return NULL;
    }
    PyObject *target;
    if (PyTuple_Check(t)) {
        target = PyTuple_New(PyTuple_GET_SIZE(t));
        if (target == NULL) {
            return NULL;
        }
        for (Py_ssize_t k = 0; k < PyTuple_GET_SIZE(t); k++) {
            PyTuple_SET_ITEM(target, k, Py_NewRef(PyTuple_GET_ITEM(t, k)));
        }
    }
    else {
        target = Py_NewRef(t);
    }
    int rc = PyTuple_SetItem(target, i, Py_XNewRef(A(v)));
    if (rc < 0) {
        Py_DECREF(target);
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, target);
}

static PyObject *
tuple_setitem_shared(PyObject *m, PyObject *args)
{
    /* PyTuple_SetItem on a tuple with a second reference: refused. */
    PyObject *t, *v;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &t, &i, &v)) {
        return NULL;
    }
    Py_INCREF(t);
    int rc = PyTuple_SetItem(t, i, Py_NewRef(v));
    Py_DECREF(t);
    return int_result(rc);
}

static PyObject *
tuple_getslice(PyObject *m, PyObject *args)
{
    PyObject *t;
    Py_ssize_t lo, hi;
    if (!PyArg_ParseTuple(args, "Onn", &t, &lo, &hi)) {
        return NULL;
    }
    PyObject *r = PyTuple_GetSlice(A(t), lo, hi);
    if (r != NULL && r == t) {
        Py_DECREF(r);
        return PyUnicode_FromString("<same object>");
    }
    return obj_result(r);
}

static PyObject *
tuple_pack3(PyObject *m, PyObject *args)
{
    PyObject *a, *b, *c;
    if (!PyArg_ParseTuple(args, "OOO", &a, &b, &c)) {
        return NULL;
    }
    PyObject *r = PyTuple_Pack(3, a, b, c);
    PyObject *empty = PyTuple_Pack(0);
    if (r == NULL || empty == NULL) {
        Py_XDECREF(r);
        Py_XDECREF(empty);
        return NULL;
    }
    return Py_BuildValue("(NN)", r, empty);
}

static PyObject *
tuple_fromarray(PyObject *m, PyObject *arg)
{
    if (!PyList_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "list expected");
        return NULL;
    }
    Py_ssize_t n = PyList_GET_SIZE(arg);
    PyObject *items[16];
    if (n > 16) {
        n = 16;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        items[i] = PyList_GET_ITEM(arg, i);
    }
    return obj_result(PyTuple_FromArray(items, n));
}

static PyObject *
tuple_resize(PyObject *m, PyObject *args)
{
    /* _PyTuple_Resize on a fresh copy; new slots are filled with None. */
    PyObject *t;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "On", &t, &n)) {
        return NULL;
    }
    Py_ssize_t old = PyTuple_GET_SIZE(t);
    PyObject *v = old == 0 ? Py_NewRef(t) : PyTuple_New(old);
    if (v == NULL) {
        return NULL;
    }
    for (Py_ssize_t k = 0; k < old && v != t; k++) {
        PyTuple_SET_ITEM(v, k, Py_NewRef(PyTuple_GET_ITEM(t, k)));
    }
    if (_PyTuple_Resize(&v, n) < 0) {
        return obj_result(v);
    }
    for (Py_ssize_t k = old; k < n; k++) {
        PyTuple_SET_ITEM(v, k, Py_NewRef(Py_None));
    }
    return v;
}

static PyObject *
tuple_resize_shared(PyObject *m, PyObject *arg)
{
    /* _PyTuple_Resize of a non-tuple or a shared tuple: *pv is cleared. */
    PyObject *v = Py_NewRef(arg);
    Py_INCREF(arg);
    int rc = _PyTuple_Resize(&v, 3);
    Py_DECREF(arg);
    PyObject *r = int_result(rc);
    if (r == NULL) {
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *res = Py_BuildValue("(OsO)", exc, v == NULL ? "cleared" : "kept",
                                      Py_TYPE(exc));
        Py_XDECREF(exc);
        return res;
    }
    return r;
}

static PyObject *
tuple_nested(PyObject *m, PyObject *arg)
{
    /* Walks a tuple nested `depth` levels deep through PyTuple_GET_ITEM. */
    Py_ssize_t depth = 0;
    PyObject *t = arg;
    while (PyTuple_Check(t) && PyTuple_GET_SIZE(t) > 0) {
        t = PyTuple_GET_ITEM(t, 0);
        depth++;
    }
    return Py_BuildValue("(nO)", depth, t);
}

/* ---- struct sequences ---------------------------------------------------------------- */

static PyStructSequence_Field point_fields[] = {
    {"x", "the x coordinate"},
    {"y", "the y coordinate"},
    {"unnamed placeholder", NULL},
    {"label", "a hidden field"},
    {NULL, NULL},
};

static PyStructSequence_Desc point_desc = {
    "w11_containers.Point",
    "A point.",
    point_fields,
    3,
};

static PyTypeObject *point_type = NULL;

static PyTypeObject static_pair_type;

static PyStructSequence_Field pair_fields[] = {
    {"first", NULL},
    {"second", NULL},
    {NULL, NULL},
};

static PyStructSequence_Desc pair_desc = {
    "w11_containers.Pair",
    NULL,
    pair_fields,
    2,
};

static PyObject *
structseq_make(PyObject *m, PyObject *args)
{
    PyObject *x, *y, *z, *label;
    if (!PyArg_ParseTuple(args, "OOOO", &x, &y, &z, &label)) {
        return NULL;
    }
    PyObject *p = PyStructSequence_New(point_type);
    if (p == NULL) {
        return NULL;
    }
    PyStructSequence_SetItem(p, 0, Py_NewRef(x));
    PyStructSequence_SetItem(p, 1, Py_NewRef(y));
    PyStructSequence_SET_ITEM(p, 2, Py_NewRef(z));
    PyStructSequence_SetItem(p, 3, Py_NewRef(label));
    return p;
}

static PyObject *
structseq_items(PyObject *m, PyObject *arg)
{
    /* PyStructSequence_GetItem of every field (hidden ones included). */
    Py_ssize_t n = PyTuple_GET_SIZE(arg);
    Py_ssize_t total = n + 1;
    PyObject *r = PyList_New(0);
    if (r == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < total; i++) {
        PyObject *item = PyStructSequence_GetItem(arg, i);
        if (PyList_Append(r, item == NULL ? Py_None : item) < 0) {
            Py_DECREF(r);
            return NULL;
        }
    }
    return r;
}

static PyObject *
structseq_pair(PyObject *m, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    PyObject *p = PyStructSequence_New(&static_pair_type);
    if (p == NULL) {
        return NULL;
    }
    PyStructSequence_SetItem(p, 0, Py_NewRef(a));
    PyStructSequence_SetItem(p, 1, Py_NewRef(b));
    return p;
}

static PyObject *
structseq_unnamed(PyObject *m, PyObject *Py_UNUSED(ignored))
{
    return PyUnicode_FromString(PyStructSequence_UnnamedField);
}

/* ---- lists ------------------------------------------------------------------------- */

static PyObject *
list_new_items(PyObject *m, PyObject *arg)
{
    /* PyList_New(n), then PyList_SET_ITEM of n ints. */
    Py_ssize_t n = PyLong_AsSsize_t(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *l = PyList_New(n);
    if (l == NULL) {
        return obj_result(NULL);
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *v = PyLong_FromSsize_t(i * 10);
        if (v == NULL) {
            Py_DECREF(l);
            return NULL;
        }
        PyList_SET_ITEM(l, i, v);
    }
    return Py_BuildValue("(nN)", PyList_GET_SIZE(l), l);
}

static PyObject *
list_size(PyObject *m, PyObject *arg)
{
    return int_result(PyList_Size(A(arg)));
}

static PyObject *
list_getitem(PyObject *m, PyObject *args)
{
    PyObject *l;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "On", &l, &i)) {
        return NULL;
    }
    return borrowed_result(PyList_GetItem(A(l), i));
}

static PyObject *
list_getitemref(PyObject *m, PyObject *args)
{
    PyObject *l;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "On", &l, &i)) {
        return NULL;
    }
    return obj_result(PyList_GetItemRef(A(l), i));
}

static PyObject *
list_setitem(PyObject *m, PyObject *args)
{
    PyObject *l, *v;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &l, &i, &v)) {
        return NULL;
    }
    return int_result(PyList_SetItem(A(l), i, Py_XNewRef(A(v))));
}

static PyObject *
list_insert(PyObject *m, PyObject *args)
{
    PyObject *l, *v;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &l, &i, &v)) {
        return NULL;
    }
    return int_result(PyList_Insert(A(l), i, A(v)));
}

static PyObject *
list_append(PyObject *m, PyObject *args)
{
    PyObject *l, *v;
    if (!PyArg_ParseTuple(args, "OO", &l, &v)) {
        return NULL;
    }
    return int_result(PyList_Append(A(l), A(v)));
}

static PyObject *
list_getslice(PyObject *m, PyObject *args)
{
    PyObject *l;
    Py_ssize_t lo, hi;
    if (!PyArg_ParseTuple(args, "Onn", &l, &lo, &hi)) {
        return NULL;
    }
    return obj_result(PyList_GetSlice(A(l), lo, hi));
}

static PyObject *
list_setslice(PyObject *m, PyObject *args)
{
    PyObject *l, *v;
    Py_ssize_t lo, hi;
    if (!PyArg_ParseTuple(args, "OnnO", &l, &lo, &hi, &v)) {
        return NULL;
    }
    return int_result(PyList_SetSlice(A(l), lo, hi, A(v)));
}

static PyObject *
list_sort(PyObject *m, PyObject *arg)
{
    return int_result(PyList_Sort(A(arg)));
}

static PyObject *
list_reverse(PyObject *m, PyObject *arg)
{
    return int_result(PyList_Reverse(A(arg)));
}

static PyObject *
list_astuple(PyObject *m, PyObject *arg)
{
    return obj_result(PyList_AsTuple(A(arg)));
}

static PyObject *
list_extend(PyObject *m, PyObject *args)
{
    PyObject *l, *v;
    if (!PyArg_ParseTuple(args, "OO", &l, &v)) {
        return NULL;
    }
    return int_result(PyList_Extend(A(l), A(v)));
}

static PyObject *
list_clear(PyObject *m, PyObject *arg)
{
    return int_result(PyList_Clear(A(arg)));
}

static PyObject *
list_set_item_macro(PyObject *m, PyObject *args)
{
    /* old = PyList_GET_ITEM(l, i); PyList_SET_ITEM(l, i, v); Py_DECREF(old): the list's
       reference to the old item passes to the caller. Returns the old item. */
    PyObject *l, *v;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &l, &i, &v)) {
        return NULL;
    }
    PyObject *old = PyList_GET_ITEM(l, i);
    PyObject *keep = Py_NewRef(old);
    PyList_SET_ITEM(l, i, Py_NewRef(v));
    Py_DECREF(old);
    if (collect_quietly() < 0) {
        Py_DECREF(keep);
        return NULL;
    }
    return keep;
}

/* ---- dicts ------------------------------------------------------------------------- */

static PyObject *
dict_getitem(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    return borrowed_result(PyDict_GetItem(A(d), A(k)));
}

static PyObject *
dict_getitemwitherror(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    return borrowed_result(PyDict_GetItemWithError(A(d), A(k)));
}

static PyObject *
dict_getitemref(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    PyObject *result = Py_None;
    int rc = PyDict_GetItemRef(A(d), A(k), &result);
    if (rc < 0) {
        if (result != NULL) {
            return PyUnicode_FromString("<-1 with result set>");
        }
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, result == NULL ? PyUnicode_FromString("<NULL>") : result);
}

static PyObject *
dict_getitemstring(PyObject *m, PyObject *args)
{
    PyObject *d;
    const char *k;
    if (!PyArg_ParseTuple(args, "Os", &d, &k)) {
        return NULL;
    }
    return borrowed_result(PyDict_GetItemString(A(d), k));
}

static PyObject *
dict_getitemstringref(PyObject *m, PyObject *args)
{
    PyObject *d;
    const char *k;
    if (!PyArg_ParseTuple(args, "Os", &d, &k)) {
        return NULL;
    }
    PyObject *result = Py_None;
    int rc = PyDict_GetItemStringRef(A(d), k, &result);
    if (rc < 0) {
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, result == NULL ? PyUnicode_FromString("<NULL>") : result);
}

static PyObject *
dict_knownhash(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    Py_hash_t h = PyObject_Hash(k);
    if (h == -1) {
        return NULL;
    }
    return borrowed_result(_PyDict_GetItem_KnownHash(A(d), k, h));
}

static PyObject *
dict_setitem(PyObject *m, PyObject *args)
{
    PyObject *d, *k, *v;
    if (!PyArg_ParseTuple(args, "OOO", &d, &k, &v)) {
        return NULL;
    }
    return int_result(PyDict_SetItem(A(d), A(k), A(v)));
}

static PyObject *
dict_setitemstring(PyObject *m, PyObject *args)
{
    PyObject *d, *v;
    const char *k;
    if (!PyArg_ParseTuple(args, "OsO", &d, &k, &v)) {
        return NULL;
    }
    return int_result(PyDict_SetItemString(A(d), k, A(v)));
}

static PyObject *
dict_delitem(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    return int_result(PyDict_DelItem(A(d), A(k)));
}

static PyObject *
dict_delitemstring(PyObject *m, PyObject *args)
{
    PyObject *d;
    const char *k;
    if (!PyArg_ParseTuple(args, "Os", &d, &k)) {
        return NULL;
    }
    return int_result(PyDict_DelItemString(A(d), k));
}

static PyObject *
dict_contains(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    return int_result(PyDict_Contains(A(d), A(k)));
}

static PyObject *
dict_containsstring(PyObject *m, PyObject *args)
{
    PyObject *d;
    const char *k;
    if (!PyArg_ParseTuple(args, "Os", &d, &k)) {
        return NULL;
    }
    return int_result(PyDict_ContainsString(A(d), k));
}

static PyObject *
dict_size(PyObject *m, PyObject *arg)
{
    return int_result(PyDict_Size(A(arg)));
}

static PyObject *
dict_clear(PyObject *m, PyObject *arg)
{
    PyDict_Clear(A(arg));
    return obj_result(Py_NewRef(Py_None));
}

static PyObject *
dict_next(PyObject *m, PyObject *arg)
{
    /* Every (pos, key, value) PyDict_Next yields; the borrowed keys and values are kept in
       an array and read only after a collection. */
    PyObject *keys[64], *values[64];
    Py_ssize_t positions[64];
    Py_ssize_t pos = 0, n = 0;
    PyObject *key, *value;
    while (n < 64 && PyDict_Next(arg, &pos, &key, &value)) {
        keys[n] = key;
        values[n] = value;
        positions[n] = pos;
        n++;
    }
    if (collect_quietly() < 0) {
        return NULL;
    }
    PyObject *r = PyList_New(n);
    if (r == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *entry = Py_BuildValue("(nOO)", positions[i], keys[i], values[i]);
        if (entry == NULL) {
            Py_DECREF(r);
            return NULL;
        }
        PyList_SET_ITEM(r, i, entry);
    }
    return r;
}

static PyObject *
dict_next_null(PyObject *m, PyObject *arg)
{
    /* PyDict_Next with NULL key/value pointers, and on a non-dict. */
    Py_ssize_t pos = 0, count = 0;
    while (PyDict_Next(arg, &pos, NULL, NULL)) {
        count++;
    }
    return Py_BuildValue("(nn)", count, pos);
}

static PyObject *
dict_keys(PyObject *m, PyObject *arg)
{
    return obj_result(PyDict_Keys(A(arg)));
}

static PyObject *
dict_values(PyObject *m, PyObject *arg)
{
    return obj_result(PyDict_Values(A(arg)));
}

static PyObject *
dict_items(PyObject *m, PyObject *arg)
{
    return obj_result(PyDict_Items(A(arg)));
}

static PyObject *
dict_copy(PyObject *m, PyObject *arg)
{
    return obj_result(PyDict_Copy(A(arg)));
}

static PyObject *
dict_update(PyObject *m, PyObject *args)
{
    PyObject *d, *o;
    if (!PyArg_ParseTuple(args, "OO", &d, &o)) {
        return NULL;
    }
    return int_result(PyDict_Update(A(d), A(o)));
}

static PyObject *
dict_merge(PyObject *m, PyObject *args)
{
    PyObject *d, *o;
    int override;
    if (!PyArg_ParseTuple(args, "OOi", &d, &o, &override)) {
        return NULL;
    }
    return int_result(PyDict_Merge(A(d), A(o), override));
}

static PyObject *
dict_mergefromseq2(PyObject *m, PyObject *args)
{
    PyObject *d, *o;
    int override;
    if (!PyArg_ParseTuple(args, "OOi", &d, &o, &override)) {
        return NULL;
    }
    return int_result(PyDict_MergeFromSeq2(A(d), A(o), override));
}

static PyObject *
dict_setdefault(PyObject *m, PyObject *args)
{
    PyObject *d, *k, *v;
    if (!PyArg_ParseTuple(args, "OOO", &d, &k, &v)) {
        return NULL;
    }
    return borrowed_result(PyDict_SetDefault(A(d), A(k), A(v)));
}

static PyObject *
dict_setdefaultref(PyObject *m, PyObject *args)
{
    PyObject *d, *k, *v;
    if (!PyArg_ParseTuple(args, "OOO", &d, &k, &v)) {
        return NULL;
    }
    PyObject *result = Py_None;
    int rc = PyDict_SetDefaultRef(A(d), A(k), A(v), &result);
    if (rc < 0) {
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, result == NULL ? PyUnicode_FromString("<NULL>") : result);
}

static PyObject *
dict_pop(PyObject *m, PyObject *args)
{
    PyObject *d, *k;
    if (!PyArg_ParseTuple(args, "OO", &d, &k)) {
        return NULL;
    }
    PyObject *result = Py_None;
    int rc = PyDict_Pop(A(d), A(k), &result);
    if (rc < 0) {
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, result == NULL ? PyUnicode_FromString("<NULL>") : result);
}

static PyObject *
dict_popstring(PyObject *m, PyObject *args)
{
    PyObject *d;
    const char *k;
    if (!PyArg_ParseTuple(args, "Os", &d, &k)) {
        return NULL;
    }
    int rc = PyDict_PopString(A(d), k, NULL);
    return int_result(rc);
}

static PyObject *
dict_presized(PyObject *m, PyObject *arg)
{
    Py_ssize_t n = PyLong_AsSsize_t(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    return obj_result(_PyDict_NewPresized(n));
}

static PyObject *
frozendict_new(PyObject *m, PyObject *arg)
{
    return obj_result(PyFrozenDict_New(A(arg)));
}

static PyObject *
dict_checks(PyObject *m, PyObject *arg)
{
    return Py_BuildValue("(iiiiii)", PyDict_Check(arg), PyDict_CheckExact(arg),
                         PyFrozenDict_Check(arg), PyFrozenDict_CheckExact(arg),
                         PyAnyDict_Check(arg), PyAnyDict_CheckExact(arg));
}

/* Dict watchers: events are recorded as (event, key, new_value) tuples. */
static PyObject *watch_log = NULL;

static int
watch_callback(PyDict_WatchEvent event, PyObject *dict, PyObject *key, PyObject *new_value)
{
    if (watch_log == NULL) {
        return 0;
    }
    static const char *names[] = {"ADDED", "MODIFIED", "DELETED", "CLONED", "CLEARED",
                                  "DEALLOCATED"};
    PyObject *entry = Py_BuildValue("(sOO)", names[event], key == NULL ? Py_None : key,
                                    new_value == NULL ? Py_None : new_value);
    if (entry == NULL) {
        return -1;
    }
    int rc = PyList_Append(watch_log, entry);
    Py_DECREF(entry);
    return rc;
}

static PyObject *
dict_watch_events(PyObject *m, PyObject *arg)
{
    /* Watches `arg`, applies a fixed series of changes, returns the events. */
    int id = PyDict_AddWatcher(watch_callback);
    if (id < 0) {
        return NULL;
    }
    watch_log = PyList_New(0);
    if (watch_log == NULL) {
        return NULL;
    }
    PyObject *k = PyUnicode_FromString("k");
    PyObject *one = PyLong_FromLong(1);
    PyObject *two = PyLong_FromLong(2);
    int ok = k != NULL && one != NULL && two != NULL && PyDict_Watch(id, arg) == 0 &&
             PyDict_SetItem(arg, k, one) == 0 && PyDict_SetItem(arg, k, two) == 0 &&
             PyDict_DelItem(arg, k) == 0;
    if (ok) {
        PyDict_Clear(arg);
        ok = PyDict_Unwatch(id, arg) == 0 && PyDict_SetItem(arg, k, one) == 0 &&
             PyDict_ClearWatcher(id) == 0;
    }
    Py_XDECREF(k);
    Py_XDECREF(one);
    Py_XDECREF(two);
    PyObject *log = watch_log;
    watch_log = NULL;
    if (!ok) {
        Py_DECREF(log);
        return NULL;
    }
    return log;
}

static PyObject *
dict_watch_errors(PyObject *m, PyObject *args)
{
    PyObject *d;
    int id;
    if (!PyArg_ParseTuple(args, "Oi", &d, &id)) {
        return NULL;
    }
    PyObject *r = PyList_New(0);
    if (r == NULL) {
        return NULL;
    }
    int rcs[3];
    rcs[0] = PyDict_Watch(id, d);
    PyObject *e0 = PyErr_GetRaisedException();
    rcs[1] = PyDict_Unwatch(id, d);
    PyObject *e1 = PyErr_GetRaisedException();
    rcs[2] = PyDict_ClearWatcher(id);
    PyObject *e2 = PyErr_GetRaisedException();
    PyObject *excs[3] = {e0, e1, e2};
    for (int i = 0; i < 3; i++) {
        PyObject *entry = Py_BuildValue("(iO)", rcs[i], excs[i] == NULL ? Py_None : excs[i]);
        Py_XDECREF(excs[i]);
        if (entry == NULL || PyList_Append(r, entry) < 0) {
            Py_XDECREF(entry);
            Py_DECREF(r);
            return NULL;
        }
        Py_DECREF(entry);
    }
    return r;
}

/* ---- sets -------------------------------------------------------------------------- */

static PyObject *
set_new(PyObject *m, PyObject *arg)
{
    return obj_result(PySet_New(A(arg)));
}

static PyObject *
frozenset_new(PyObject *m, PyObject *arg)
{
    return obj_result(PyFrozenSet_New(A(arg)));
}

static PyObject *
set_add(PyObject *m, PyObject *args)
{
    PyObject *s, *k;
    if (!PyArg_ParseTuple(args, "OO", &s, &k)) {
        return NULL;
    }
    return int_result(PySet_Add(A(s), A(k)));
}

/* CPython declares it in an internal header but exports it (numba's generated code calls it). */
extern int _PySet_Update(PyObject *set, PyObject *iterable);

static PyObject *
set_update(PyObject *m, PyObject *args)
{
    PyObject *s, *it;
    if (!PyArg_ParseTuple(args, "OO", &s, &it)) {
        return NULL;
    }
    return int_result(_PySet_Update(A(s), A(it)));
}

static PyObject *
frozenset_fill(PyObject *m, PyObject *arg)
{
    /* A fresh frozenset C holds alone may be filled with PySet_Add. */
    PyObject *f = PyFrozenSet_New(NULL);
    if (f == NULL) {
        return NULL;
    }
    if (PySet_Add(f, arg) < 0 || PySet_Add(f, arg) < 0) {
        Py_DECREF(f);
        return NULL;
    }
    return f;
}

static PyObject *
set_discard(PyObject *m, PyObject *args)
{
    PyObject *s, *k;
    if (!PyArg_ParseTuple(args, "OO", &s, &k)) {
        return NULL;
    }
    return int_result(PySet_Discard(A(s), A(k)));
}

static PyObject *
set_contains(PyObject *m, PyObject *args)
{
    PyObject *s, *k;
    if (!PyArg_ParseTuple(args, "OO", &s, &k)) {
        return NULL;
    }
    return int_result(PySet_Contains(A(s), A(k)));
}

static PyObject *
set_pop(PyObject *m, PyObject *arg)
{
    return obj_result(PySet_Pop(A(arg)));
}

static PyObject *
set_clear(PyObject *m, PyObject *arg)
{
    return int_result(PySet_Clear(A(arg)));
}

static PyObject *
set_size(PyObject *m, PyObject *arg)
{
    return int_result(PySet_Size(A(arg)));
}

static PyObject *
set_checks(PyObject *m, PyObject *arg)
{
    return Py_BuildValue("(iiiiii)", PySet_Check(arg), PySet_CheckExact(arg),
                         PyFrozenSet_Check(arg), PyFrozenSet_CheckExact(arg),
                         PyAnySet_Check(arg), PyAnySet_CheckExact(arg));
}

/* ---- cells ------------------------------------------------------------------------- */

static PyObject *
cell_roundtrip(PyObject *m, PyObject *arg)
{
    /* PyCell_New(arg), PyCell_Get, PyCell_Set(None), PyCell_GET, PyCell_SET(NULL). */
    PyObject *cell = PyCell_New(A(arg));
    if (cell == NULL) {
        return NULL;
    }
    PyObject *first = PyCell_Get(cell);
    if (first == NULL && PyErr_Occurred()) {
        Py_DECREF(cell);
        return NULL;
    }
    PyObject *borrowed = PyCell_GET(cell);
    int same = borrowed == first;
    if (PyCell_Set(cell, Py_None) < 0) {
        Py_XDECREF(first);
        Py_DECREF(cell);
        return NULL;
    }
    PyObject *old = PyCell_GET(cell);
    PyCell_SET(cell, NULL);
    Py_XDECREF(old);
    PyObject *after = PyCell_GET(cell);
    PyObject *r = Py_BuildValue("(OiOO)", first == NULL ? Py_None : first, same,
                                PyCell_Check(cell) ? Py_True : Py_False,
                                after == NULL ? Py_None : after);
    Py_XDECREF(first);
    Py_DECREF(cell);
    return r;
}

static PyObject *
cell_errors(PyObject *m, PyObject *arg)
{
    PyObject *r1 = PyCell_Get(arg);
    PyObject *e1 = PyErr_GetRaisedException();
    int rc = PyCell_Set(arg, Py_None);
    PyObject *e2 = PyErr_GetRaisedException();
    PyObject *r = Py_BuildValue("(OOiO)", r1 == NULL ? Py_None : r1, e1 == NULL ? Py_None : e1,
                                rc, e2 == NULL ? Py_None : e2);
    Py_XDECREF(r1);
    Py_XDECREF(e1);
    Py_XDECREF(e2);
    return r;
}

static PyObject *
cell_of_closure(PyObject *m, PyObject *arg)
{
    /* The contents of the first closure cell of a Python function, through PyCell_GET, then
       replaced by PyCell_Set: the function sees the new value. */
    PyObject *closure = PyObject_GetAttrString(arg, "__closure__");
    if (closure == NULL) {
        return NULL;
    }
    PyObject *cell = PyTuple_GetItem(closure, 0);
    if (cell == NULL) {
        Py_DECREF(closure);
        return NULL;
    }
    PyObject *before = Py_XNewRef(PyCell_GET(cell));
    PyObject *value = PyLong_FromLong(99);
    int rc = value == NULL ? -1 : PyCell_Set(cell, value);
    Py_XDECREF(value);
    Py_DECREF(closure);
    if (rc < 0) {
        Py_XDECREF(before);
        return NULL;
    }
    PyObject *after = PyObject_CallNoArgs(arg);
    if (after == NULL) {
        Py_XDECREF(before);
        return NULL;
    }
    return Py_BuildValue("(NN)", before == NULL ? Py_NewRef(Py_None) : before, after);
}

/* ---- borrowed-reference survival ---------------------------------------------------- */

static PyObject *
survive_list(PyObject *m, PyObject *Py_UNUSED(ignored))
{
    /* v = new value; PyList_Append(l, v); Py_DECREF(v); collect; use v. Also a borrowed
       PyList_GET_ITEM of a float slot kept across a collection, and the item array of
       PySequence_Fast. */
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    PyObject *values[4];
    values[0] = PyFloat_FromDouble(2.5);
    values[1] = PyLong_FromLongLong(1LL << 60);
    values[2] = PyUnicode_FromString("text");
    values[3] = Py_BuildValue("(dd)", 1.0, 2.0);
    for (int i = 0; i < 4; i++) {
        if (values[i] == NULL || PyList_Append(l, values[i]) < 0) {
            Py_DECREF(l);
            return NULL;
        }
        Py_DECREF(values[i]);
    }
    PyObject *borrowed = PyList_GET_ITEM(l, 0);
    PyObject *fast = PySequence_Fast(l, "not a sequence");
    if (fast == NULL || collect_quietly() < 0) {
        Py_XDECREF(fast);
        Py_DECREF(l);
        return NULL;
    }
    PyObject **items = PySequence_Fast_ITEMS(fast);
    PyObject *r = Py_BuildValue("(OOOOOOn)", values[0], values[1], values[2], values[3],
                                borrowed, items[3], PySequence_Fast_GET_SIZE(fast));
    Py_DECREF(fast);
    Py_DECREF(l);
    return r;
}

static PyObject *
survive_dict(PyObject *m, PyObject *Py_UNUSED(ignored))
{
    /* Borrowed dict values and PyDict_SetItem-then-release values used after collections;
       the same key read twice gives the same pointer. */
    PyObject *d = PyDict_New();
    if (d == NULL) {
        return NULL;
    }
    for (int i = 0; i < 5; i++) {
        PyObject *k = PyLong_FromLong(i);
        PyObject *v = i % 2 ? PyFloat_FromDouble(i + 0.5) : PyUnicode_FromFormat("v%d", i);
        if (k == NULL || v == NULL || PyDict_SetItem(d, k, v) < 0) {
            Py_XDECREF(k);
            Py_XDECREF(v);
            Py_DECREF(d);
            return NULL;
        }
        Py_DECREF(k);
        Py_DECREF(v);
    }
    PyObject *k1 = PyLong_FromLong(1);
    PyObject *k2 = PyLong_FromLong(2);
    if (k1 == NULL || k2 == NULL) {
        Py_XDECREF(k1);
        Py_XDECREF(k2);
        Py_DECREF(d);
        return NULL;
    }
    PyObject *a = PyDict_GetItemWithError(d, k1);
    PyObject *b = PyDict_GetItem(d, k2);
    PyObject *again = PyDict_GetItemWithError(d, k1);
    Py_DECREF(k1);
    Py_DECREF(k2);
    if (a == NULL || b == NULL || collect_quietly() < 0) {
        Py_DECREF(d);
        return NULL;
    }
    PyObject *r = Py_BuildValue("(OOi)", a, b, a == again);
    Py_DECREF(d);
    return r;
}

static PyObject *
survive_tuple(PyObject *m, PyObject *arg)
{
    /* Borrowed tuple items of a tuple the caller keeps, across a collection. */
    PyObject *first = PyTuple_GetItem(arg, 0);
    PyObject *last = PyTuple_GET_ITEM(arg, PyTuple_GET_SIZE(arg) - 1);
    if (first == NULL || collect_quietly() < 0) {
        return NULL;
    }
    return Py_BuildValue("(OOi)", first, last, PyTuple_GET_ITEM(arg, 0) == first);
}

static PyMethodDef methods[] = {
    {"tuple_new_filled", tuple_new_filled, METH_VARARGS, NULL},
    {"tuple_new_null", tuple_new_null, METH_O, NULL},
    {"tuple_size", tuple_size, METH_O, NULL},
    {"tuple_getitem", tuple_getitem, METH_VARARGS, NULL},
    {"tuple_setitem_fresh", tuple_setitem_fresh, METH_VARARGS, NULL},
    {"tuple_setitem_shared", tuple_setitem_shared, METH_VARARGS, NULL},
    {"tuple_getslice", tuple_getslice, METH_VARARGS, NULL},
    {"tuple_pack3", tuple_pack3, METH_VARARGS, NULL},
    {"tuple_fromarray", tuple_fromarray, METH_O, NULL},
    {"tuple_resize", tuple_resize, METH_VARARGS, NULL},
    {"tuple_resize_shared", tuple_resize_shared, METH_O, NULL},
    {"tuple_nested", tuple_nested, METH_O, NULL},
    {"structseq_make", structseq_make, METH_VARARGS, NULL},
    {"structseq_items", structseq_items, METH_O, NULL},
    {"structseq_pair", structseq_pair, METH_VARARGS, NULL},
    {"structseq_unnamed", structseq_unnamed, METH_NOARGS, NULL},
    {"list_new_items", list_new_items, METH_O, NULL},
    {"list_size", list_size, METH_O, NULL},
    {"list_getitem", list_getitem, METH_VARARGS, NULL},
    {"list_getitemref", list_getitemref, METH_VARARGS, NULL},
    {"list_setitem", list_setitem, METH_VARARGS, NULL},
    {"list_insert", list_insert, METH_VARARGS, NULL},
    {"list_append", list_append, METH_VARARGS, NULL},
    {"list_getslice", list_getslice, METH_VARARGS, NULL},
    {"list_setslice", list_setslice, METH_VARARGS, NULL},
    {"list_sort", list_sort, METH_O, NULL},
    {"list_reverse", list_reverse, METH_O, NULL},
    {"list_astuple", list_astuple, METH_O, NULL},
    {"list_extend", list_extend, METH_VARARGS, NULL},
    {"list_clear", list_clear, METH_O, NULL},
    {"list_set_item_macro", list_set_item_macro, METH_VARARGS, NULL},
    {"dict_getitem", dict_getitem, METH_VARARGS, NULL},
    {"dict_getitemwitherror", dict_getitemwitherror, METH_VARARGS, NULL},
    {"dict_getitemref", dict_getitemref, METH_VARARGS, NULL},
    {"dict_getitemstring", dict_getitemstring, METH_VARARGS, NULL},
    {"dict_getitemstringref", dict_getitemstringref, METH_VARARGS, NULL},
    {"dict_knownhash", dict_knownhash, METH_VARARGS, NULL},
    {"dict_setitem", dict_setitem, METH_VARARGS, NULL},
    {"dict_setitemstring", dict_setitemstring, METH_VARARGS, NULL},
    {"dict_delitem", dict_delitem, METH_VARARGS, NULL},
    {"dict_delitemstring", dict_delitemstring, METH_VARARGS, NULL},
    {"dict_contains", dict_contains, METH_VARARGS, NULL},
    {"dict_containsstring", dict_containsstring, METH_VARARGS, NULL},
    {"dict_size", dict_size, METH_O, NULL},
    {"dict_clear", dict_clear, METH_O, NULL},
    {"dict_next", dict_next, METH_O, NULL},
    {"dict_next_null", dict_next_null, METH_O, NULL},
    {"dict_keys", dict_keys, METH_O, NULL},
    {"dict_values", dict_values, METH_O, NULL},
    {"dict_items", dict_items, METH_O, NULL},
    {"dict_copy", dict_copy, METH_O, NULL},
    {"dict_update", dict_update, METH_VARARGS, NULL},
    {"dict_merge", dict_merge, METH_VARARGS, NULL},
    {"dict_mergefromseq2", dict_mergefromseq2, METH_VARARGS, NULL},
    {"dict_setdefault", dict_setdefault, METH_VARARGS, NULL},
    {"dict_setdefaultref", dict_setdefaultref, METH_VARARGS, NULL},
    {"dict_pop", dict_pop, METH_VARARGS, NULL},
    {"dict_popstring", dict_popstring, METH_VARARGS, NULL},
    {"dict_presized", dict_presized, METH_O, NULL},
    {"frozendict_new", frozendict_new, METH_O, NULL},
    {"dict_checks", dict_checks, METH_O, NULL},
    {"dict_watch_events", dict_watch_events, METH_O, NULL},
    {"dict_watch_errors", dict_watch_errors, METH_VARARGS, NULL},
    {"set_new", set_new, METH_O, NULL},
    {"frozenset_new", frozenset_new, METH_O, NULL},
    {"set_add", set_add, METH_VARARGS, NULL},
    {"set_update", set_update, METH_VARARGS, NULL},
    {"frozenset_fill", frozenset_fill, METH_O, NULL},
    {"set_discard", set_discard, METH_VARARGS, NULL},
    {"set_contains", set_contains, METH_VARARGS, NULL},
    {"set_pop", set_pop, METH_O, NULL},
    {"set_clear", set_clear, METH_O, NULL},
    {"set_size", set_size, METH_O, NULL},
    {"set_checks", set_checks, METH_O, NULL},
    {"cell_roundtrip", cell_roundtrip, METH_O, NULL},
    {"cell_errors", cell_errors, METH_O, NULL},
    {"cell_of_closure", cell_of_closure, METH_O, NULL},
    {"survive_list", survive_list, METH_NOARGS, NULL},
    {"survive_dict", survive_dict, METH_NOARGS, NULL},
    {"survive_tuple", survive_tuple, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w11_containers", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w11_containers(void)
{
    PyObject *m = PyModule_Create(&module);
    if (m == NULL) {
        return NULL;
    }
    null_sentinel = PyList_New(0);
    point_fields[2].name = PyStructSequence_UnnamedField;
    point_type = PyStructSequence_NewType(&point_desc);
    if (null_sentinel == NULL || point_type == NULL ||
        PyStructSequence_InitType2(&static_pair_type, &pair_desc) < 0 ||
        PyModule_AddObjectRef(m, "NULL", null_sentinel) < 0 ||
        PyModule_AddObjectRef(m, "Point", (PyObject *)point_type) < 0 ||
        PyModule_AddObjectRef(m, "Pair", (PyObject *)&static_pair_type) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
