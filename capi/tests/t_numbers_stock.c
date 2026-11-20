/* The raw integer probes for t_numbers, linked into both test extensions. */
#include <Python.h>

#if PY_VERSION_HEX != 0x030f02f0
#  error "expected final CPython 3.15.2 headers"
#endif
#if defined(X2_CAPI) || defined(_Py_X2_LIVE_SIZE_FLAG)
#  error "use pristine CPython headers, not x2's C API headers"
#endif
#if defined(Py_LIMITED_API) || defined(Py_TARGET_ABI3T) || defined(Py_GIL_DISABLED) \
    || defined(Py_DEBUG) || defined(Py_REF_DEBUG) || defined(Py_TRACE_REFS) \
    || defined(Py_STATS) || defined(Py_BUILD_CORE) || defined(Py_BUILD_CORE_BUILTIN) \
    || defined(Py_BUILD_CORE_MODULE) || PyLong_SHIFT != 30
#  error "expected ordinary GIL release headers with 30-bit digits"
#endif

int
t_numbers_stock_compact(const PyLongObject *o, Py_ssize_t *value)
{
    int is_compact = PyUnstable_Long_IsCompact(o);
    if (is_compact) {
        *value = PyUnstable_Long_CompactValue(o);
    }
    return is_compact;
}

/* Only take the digits of fixture-sized inputs; an ABI mismatch can fabricate a count. */
enum { MAX_PROBE_DIGITS = 128 };

static PyObject *
long_payload(PyObject *m, PyObject *o)
{
    if (!PyLong_Check(o)) {
        PyErr_SetString(PyExc_TypeError, "need an int");
        return NULL;
    }
    const PyLongObject *number = (const PyLongObject *)o;
    uintptr_t tag = number->long_value.lv_tag;
    uintptr_t count = tag >> _PyLong_NON_SIZE_BITS;
    if (count > (uintptr_t)MAX_PROBE_DIGITS) {
        PyErr_SetString(PyExc_AssertionError, "stock int digit count exceeds probe limit");
        return NULL;
    }
    const digit *raw = number->long_value.ob_digit;

    /* Cross-check the raw digit count. A wide export must also point into the object;
       a detached export does not establish that the object's variable tail exists.
       A scalar export checks the count implied by the value, not the allocation extent. */
    PyLongExport view;
    if (PyLong_Export(o, &view) < 0) {
        return NULL;
    }
    int inline_export = view.digits != NULL && view.digits == (const void *)raw;
    int valid;
    if (view.digits != NULL) {
        valid = inline_export && view.ndigits == (Py_ssize_t)count;
    }
    else {
        uint64_t magnitude = (uint64_t)view.value;
        if (view.value < 0) {
            magnitude = 0 - magnitude;
        }
        uintptr_t scalar_count = 0;
        for (; magnitude != 0; magnitude >>= PyLong_SHIFT) {
            scalar_count++;
        }
        valid = count == scalar_count;
    }
    PyLong_FreeExport(&view);
    if (!valid) {
        PyErr_SetString(PyExc_AssertionError, "stock int payload disagrees with export");
        return NULL;
    }

    PyObject *digits = PyTuple_New((Py_ssize_t)count);
    if (digits == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < (Py_ssize_t)count; i++) {
        PyObject *d = PyLong_FromUnsignedLong(raw[i]);
        if (d == NULL || PyTuple_SetItem(digits, i, d) < 0) {
            Py_DECREF(digits);
            return NULL;
        }
    }
    return Py_BuildValue("(KiN)", (unsigned long long)tag, inline_export, digits);
}

static PyObject *
fresh_long_payload(PyObject *m, PyObject *o)
{
    long long n = PyLong_AsLongLong(o);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *fresh = PyLong_FromLongLong(n);
    if (fresh == NULL) {
        return NULL;
    }
    PyObject *result = long_payload(m, fresh);
    Py_DECREF(fresh);
    return result;
}

static Py_ssize_t long_probe_allocs;
static Py_ssize_t long_probe_collections;
static PyObject *long_probe_collect;

static PyObject *
long_collect_in_alloc(PyObject *m, PyObject *collect)
{
    Py_XSETREF(long_probe_collect, collect == Py_None ? NULL : Py_NewRef(collect));
    Py_RETURN_NONE;
}

static PyObject *
long_collection_count(PyObject *m, PyObject *unused)
{
    return PyLong_FromSsize_t(long_probe_collections);
}

static PyObject *
long_probe_alloc(PyTypeObject *tp, Py_ssize_t nitems)
{
    long_probe_allocs++;
    if (long_probe_collect != NULL) {
        /* Invoke the builtin directly: a Python wrapper would add a driver frame. */
        PyObject *result = PyObject_CallNoArgs(long_probe_collect);
        if (result == NULL) {
            return NULL;
        }
        Py_DECREF(result);
        long_probe_collections++;
    }
    return PyType_GenericAlloc(tp, nitems);
}

static PyTypeObject LongProbe_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_numbers.LongProbe",
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_base = &PyLong_Type,
    .tp_alloc = long_probe_alloc,
};

/* _PyLong_New is deprecated but still exposed by both non-limited headers. */
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
static PyObject *
raw_long(int subtype, Py_ssize_t n)
{
    if (subtype) {
        return LongProbe_Type.tp_alloc(&LongProbe_Type, n);
    }
    return (PyObject *)_PyLong_New(n);
}
#pragma GCC diagnostic pop

static PyObject *
make_long_payload(PyObject *m, PyObject *args)
{
    int subtype, negative;
    PyObject *items;
    if (!PyArg_ParseTuple(args, "ppO!", &subtype, &negative, &PyTuple_Type, &items)) {
        return NULL;
    }
    Py_ssize_t n = PyTuple_Size(items);
    if (n < 0) {
        return NULL;
    }
    PyObject *o = raw_long(subtype, n);
    if (o == NULL) {
        return NULL;
    }
    PyLongObject *number = (PyLongObject *)o;
    digit *dst = number->long_value.ob_digit;
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *item = PyTuple_GetItem(items, i);
        if (item == NULL) {
            Py_DECREF(o);
            return NULL;
        }
        unsigned long d = PyLong_AsUnsignedLong(item);
        if (d > PyLong_MASK) {
            Py_DECREF(o);
            if (!PyErr_Occurred()) {
                PyErr_SetString(PyExc_ValueError, "digit outside base");
            }
            return NULL;
        }
        dst[i] = (digit)d;
    }
    if (n == 0) {
        dst[0] = 0;
    }
    number->long_value.lv_tag = ((uintptr_t)n << _PyLong_NON_SIZE_BITS) |
                                (n == 0 ? 1 : negative ? 2 : 0);
    return o;
}

static PyObject *
long_alloc_count(PyObject *m, PyObject *unused)
{
    return PyLong_FromSsize_t(long_probe_allocs);
}

static PyObject *
long_slot_new(PyObject *m, PyObject *args)
{
    Py_ssize_t before = long_probe_allocs;
    PyObject *o = PyLong_Type.tp_new(&LongProbe_Type, args, NULL);
    if (o == NULL) {
        return NULL;
    }
    return Py_BuildValue("(Nn)", o, long_probe_allocs - before);
}

static PyObject *
long_export_survives(PyObject *m, PyObject *unused)
{
    PyObject *o = raw_long(0, 4);
    if (o == NULL) {
        return NULL;
    }
    digit *digits = ((PyLongObject *)o)->long_value.ob_digit;
    for (int i = 0; i < 4; i++) {
        digits[i] = (digit)(i + 1);
    }
    PyLongExport view;
    if (PyLong_Export(o, &view) < 0) {
        Py_DECREF(o);
        return NULL;
    }
    int owns_storage = Py_REFCNT(o) == 2 && view.digits == (const void *)digits;
    Py_DECREF(o);
    PyGC_Collect();
    const digit *exported = view.digits;
    int intact = owns_storage && view.ndigits == 4 && exported[0] == 1 && exported[3] == 4;
    PyLong_FreeExport(&view);
    return PyBool_FromLong(intact);
}

static PyObject *
long_roundtrip_identity(PyObject *m, PyObject *args)
{
    PyObject *o, *callback;
    if (!PyArg_ParseTuple(args, "OO", &o, &callback)) {
        return NULL;
    }
    PyObject *back = PyObject_CallOneArg(callback, o);
    if (back == NULL) {
        return NULL;
    }
    int same = back == o;
    Py_DECREF(back);
    return PyBool_FromLong(same);
}

static PyMethodDef methods[] = {
    {"long_payload", long_payload, METH_O, NULL},
    {"fresh_long_payload", fresh_long_payload, METH_O, NULL},
    {"make_long_payload", make_long_payload, METH_VARARGS, NULL},
    {"long_slot_new", long_slot_new, METH_VARARGS, NULL},
    {"long_alloc_count", long_alloc_count, METH_NOARGS, NULL},
    {"long_collect_in_alloc", long_collect_in_alloc, METH_O, NULL},
    {"long_collection_count", long_collection_count, METH_NOARGS, NULL},
    {"long_export_survives", long_export_survives, METH_NOARGS, NULL},
    {"long_roundtrip_identity", long_roundtrip_identity, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

int
t_numbers_add_stock_longs(PyObject *m)
{
    if (PyType_Ready(&LongProbe_Type) < 0 ||
        PyModule_AddObjectRef(m, "LongProbe", (PyObject *)&LongProbe_Type) < 0) {
        return -1;
    }
    return PyModule_AddFunctions(m, methods);
}
