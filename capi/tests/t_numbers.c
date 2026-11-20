/* The number API: PyLong conversions in both directions (every width, overflow and mask
   forms, native bytes, the export/import digit API, strings), PyFloat (conversion, packing,
   info), PyComplex and the Py_complex arithmetic, PyBool, the PyNumber protocol (binary,
   in-place, ternary power, unary, index, conversions) and the PyOS string/double helpers. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <errno.h>
#include <float.h>
#include <string.h>

#define ERRCHECK(cond) do { if ((cond) && PyErr_Occurred()) return NULL; } while (0)

/* Compiled with pristine headers, even for the x2 build of this module. */
int t_numbers_stock_compact(const PyLongObject *o, Py_ssize_t *value);
int t_numbers_add_stock_longs(PyObject *m);

static PyObject *
as_long(PyObject *m, PyObject *o)
{
    long v = PyLong_AsLong(o);
    ERRCHECK(v == -1);
    return PyLong_FromLong(v);
}

static PyObject *
as_long_and_overflow(PyObject *m, PyObject *o)
{
    int overflow = 99;
    long v = PyLong_AsLongAndOverflow(o, &overflow);
    ERRCHECK(v == -1);
    return Py_BuildValue("(li)", v, overflow);
}

static PyObject *
as_longlong_and_overflow(PyObject *m, PyObject *o)
{
    int overflow = 99;
    long long v = PyLong_AsLongLongAndOverflow(o, &overflow);
    ERRCHECK(v == -1);
    return Py_BuildValue("(Li)", v, overflow);
}

static PyObject *
as_unsigned_long(PyObject *m, PyObject *o)
{
    unsigned long v = PyLong_AsUnsignedLong(o);
    ERRCHECK(v == (unsigned long)-1);
    return PyLong_FromUnsignedLong(v);
}

static PyObject *
as_unsigned_long_mask(PyObject *m, PyObject *o)
{
    unsigned long v = PyLong_AsUnsignedLongMask(o);
    ERRCHECK(v == (unsigned long)-1);
    return PyLong_FromUnsignedLong(v);
}

static PyObject *
as_longlong(PyObject *m, PyObject *o)
{
    long long v = PyLong_AsLongLong(o);
    ERRCHECK(v == -1);
    return PyLong_FromLongLong(v);
}

static PyObject *
as_unsigned_longlong(PyObject *m, PyObject *o)
{
    unsigned long long v = PyLong_AsUnsignedLongLong(o);
    ERRCHECK(v == (unsigned long long)-1);
    return PyLong_FromUnsignedLongLong(v);
}

static PyObject *
as_unsigned_longlong_mask(PyObject *m, PyObject *o)
{
    unsigned long long v = PyLong_AsUnsignedLongLongMask(o);
    ERRCHECK(v == (unsigned long long)-1);
    return PyLong_FromUnsignedLongLong(v);
}

static PyObject *
as_ssize_t(PyObject *m, PyObject *o)
{
    Py_ssize_t v = PyLong_AsSsize_t(o);
    ERRCHECK(v == -1);
    return PyLong_FromSsize_t(v);
}

static PyObject *
as_size_t(PyObject *m, PyObject *o)
{
    size_t v = PyLong_AsSize_t(o);
    ERRCHECK(v == (size_t)-1);
    return PyLong_FromSize_t(v);
}

static PyObject *
as_int(PyObject *m, PyObject *o)
{
    int v = PyLong_AsInt(o);
    ERRCHECK(v == -1);
    return PyLong_FromLong(v);
}

static PyObject *
as_double(PyObject *m, PyObject *o)
{
    double v = PyLong_AsDouble(o);
    ERRCHECK(v == -1.0);
    return PyFloat_FromDouble(v);
}

static PyObject *
as_void_ptr(PyObject *m, PyObject *o)
{
    void *v = PyLong_AsVoidPtr(o);
    ERRCHECK(v == NULL);
    PyObject *back = PyLong_FromVoidPtr(v);
    return back;
}

static PyObject *
fixed_width(PyObject *m, PyObject *o)
{
    int32_t i32 = 7;
    uint32_t u32 = 7;
    int64_t i64 = 7;
    uint64_t u64 = 7;
    PyObject *result = PyList_New(0);
    PyObject *item;
#define ONE(call, fmt, var, from) \
    if (call(o, &var) < 0) { \
        PyObject *exc = PyErr_GetRaisedException(); \
        item = Py_BuildValue("(sO)", #call, (PyObject *)Py_TYPE(exc)); \
        Py_DECREF(exc); \
    } else { \
        item = Py_BuildValue("(sN)", #call, from(var)); \
    } \
    PyList_Append(result, item); \
    Py_DECREF(item);
    ONE(PyLong_AsInt32, "i", i32, PyLong_FromInt32)
    ONE(PyLong_AsUInt32, "I", u32, PyLong_FromUInt32)
    ONE(PyLong_AsInt64, "L", i64, PyLong_FromInt64)
    ONE(PyLong_AsUInt64, "K", u64, PyLong_FromUInt64)
#undef ONE
    return result;
}

static PyObject *
from_double(PyObject *m, PyObject *o)
{
    return PyLong_FromDouble(PyFloat_AsDouble(o));
}

static PyObject *
from_string(PyObject *m, PyObject *args)
{
    const char *s;
    int base;
    if (!PyArg_ParseTuple(args, "yi", &s, &base)) {
        return NULL;
    }
    char *end = NULL;
    PyObject *r = PyLong_FromString(s, &end, base);
    if (r == NULL) {
        return NULL;
    }
    return Py_BuildValue("(Nn)", r, (Py_ssize_t)(end - s));
}

static PyObject *
from_unicode(PyObject *m, PyObject *args)
{
    PyObject *u;
    int base;
    if (!PyArg_ParseTuple(args, "Oi", &u, &base)) {
        return NULL;
    }
    return PyLong_FromUnicodeObject(u, base);
}

static PyObject *
as_native_bytes(PyObject *m, PyObject *args)
{
    PyObject *o;
    Py_ssize_t n;
    int flags;
    if (!PyArg_ParseTuple(args, "Oni", &o, &n, &flags)) {
        return NULL;
    }
    unsigned char buffer[64];
    memset(buffer, 0xcc, sizeof buffer);
    Py_ssize_t r = PyLong_AsNativeBytes(o, n ? buffer : NULL, n, flags);
    if (r < 0) {
        return NULL;
    }
    return Py_BuildValue("(ny#)", r, buffer, n);
}

static PyObject *
from_native_bytes(PyObject *m, PyObject *args)
{
    const char *s;
    Py_ssize_t n;
    int flags;
    int is_unsigned;
    if (!PyArg_ParseTuple(args, "y#ip", &s, &n, &flags, &is_unsigned)) {
        return NULL;
    }
    if (is_unsigned) {
        return PyLong_FromUnsignedNativeBytes(s, (size_t)n, flags);
    }
    return PyLong_FromNativeBytes(s, (size_t)n, flags);
}

static PyObject *
byte_array(PyObject *m, PyObject *args)
{
    PyObject *o;
    Py_ssize_t n;
    int little, is_signed;
    if (!PyArg_ParseTuple(args, "Onpp", &o, &n, &little, &is_signed)) {
        return NULL;
    }
    unsigned char buffer[64];
    memset(buffer, 0xcc, sizeof buffer);
    if (_PyLong_AsByteArray((PyLongObject *)o, buffer, (size_t)n, little, is_signed, 1) < 0) {
        return NULL;
    }
    PyObject *back = _PyLong_FromByteArray(buffer, (size_t)n, little, is_signed);
    if (back == NULL) {
        return NULL;
    }
    return Py_BuildValue("(y#N)", buffer, n, back);
}

static PyObject *
signs(PyObject *m, PyObject *o)
{
    int sign = 7;
    int r = PyLong_GetSign(o, &sign);
    if (r < 0) {
        return NULL;
    }
    int pos = PyLong_IsPositive(o);
    int neg = PyLong_IsNegative(o);
    int zero = PyLong_IsZero(o);
    if (pos < 0 || neg < 0 || zero < 0) {
        return NULL;
    }
    _Py_COMP_DIAG_PUSH
    _Py_COMP_DIAG_IGNORE_DEPR_DECLS
    int old = _PyLong_Sign(o);
    _Py_COMP_DIAG_POP
    return Py_BuildValue("(iiiiiL)", sign, pos, neg, zero, old, (long long)_PyLong_NumBits(o));
}

static PyObject *
sign_error(PyObject *m, PyObject *o)
{
    int sign = 7;
    PyObject *errors = PyList_New(0);
    int results[4];
    results[0] = PyLong_GetSign(o, &sign);
    results[1] = PyLong_IsPositive(o);
    results[2] = PyLong_IsNegative(o);
    results[3] = PyLong_IsZero(o);
    for (int i = 0; i < 4; i++) {
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *item = Py_BuildValue("(iO)", results[i], exc ? PyObject_Str(exc) : Py_None);
        Py_XDECREF(exc);
        PyList_Append(errors, item);
        Py_DECREF(item);
        if (i == 0) {
            results[1] = PyLong_IsPositive(o);
        }
        if (i == 1) {
            results[2] = PyLong_IsNegative(o);
        }
        if (i == 2) {
            results[3] = PyLong_IsZero(o);
        }
    }
    return errors;
}

static PyObject *
compact(PyObject *m, PyObject *o)
{
    if (!PyLong_Check(o)) {
        PyErr_SetString(PyExc_TypeError, "need an int");
        return NULL;
    }
    PyLongObject *number = (PyLongObject *)o;
    int is_compact = PyUnstable_Long_IsCompact(number);
    Py_ssize_t value = is_compact ? PyUnstable_Long_CompactValue(number) : 0;
    Py_ssize_t stock_value = 0;
    int stock_is_compact = t_numbers_stock_compact(number, &stock_value);
    if (!!is_compact != !!stock_is_compact || value != stock_value) {
        PyErr_SetString(PyExc_AssertionError, "stock and source-header compact int checks disagree");
        return NULL;
    }
    if (!is_compact) {
        return Py_BuildValue("(iO)", 0, Py_None);
    }
    return Py_BuildValue("(in)", 1, value);
}

static PyObject *
copy(PyObject *m, PyObject *o)
{
    PyObject *c = _PyLong_Copy((PyLongObject *)o);
    if (c == NULL) {
        return NULL;
    }
    return Py_BuildValue("(NO)", c, Py_TYPE(c));
}

static PyObject *
long_info(PyObject *m, PyObject *unused)
{
    const PyLongLayout *layout = PyLong_GetNativeLayout();
    return Py_BuildValue("(N(iiii))", PyLong_GetInfo(), layout->bits_per_digit,
                         layout->digit_size, layout->digits_order, layout->digit_endianness);
}

static PyObject *
export(PyObject *m, PyObject *o)
{
    PyLongExport e;
    if (PyLong_Export(o, &e) < 0) {
        return NULL;
    }
    PyObject *result;
    if (e.digits == NULL) {
        result = Py_BuildValue("(sL)", "value", (long long)e.value);
    }
    else {
        const PyLongLayout *layout = PyLong_GetNativeLayout();
        PyObject *digits = PyList_New(e.ndigits);
        for (Py_ssize_t i = 0; i < e.ndigits; i++) {
            unsigned long long d;
            if (layout->digit_size == 4) {
                d = ((const uint32_t *)e.digits)[i];
            }
            else {
                d = ((const uint16_t *)e.digits)[i];
            }
            PyList_SET_ITEM(digits, i, PyLong_FromUnsignedLongLong(d));
        }
        result = Py_BuildValue("(siN)", "digits", e.negative, digits);
    }
    PyLong_FreeExport(&e);
    return result;
}

static PyObject *
writer(PyObject *m, PyObject *args)
{
    int negative;
    PyObject *digits;
    int discard = 0;
    if (!PyArg_ParseTuple(args, "pO|p", &negative, &digits, &discard)) {
        return NULL;
    }
    Py_ssize_t n = PyList_Size(digits);
    void *buffer;
    PyLongWriter *w = PyLongWriter_Create(negative, n, &buffer);
    if (w == NULL) {
        return NULL;
    }
    const PyLongLayout *layout = PyLong_GetNativeLayout();
    for (Py_ssize_t i = 0; i < n; i++) {
        unsigned long long d = PyLong_AsUnsignedLongLong(PyList_GET_ITEM(digits, i));
        if (layout->digit_size == 4) {
            ((uint32_t *)buffer)[i] = (uint32_t)d;
        }
        else {
            ((uint16_t *)buffer)[i] = (uint16_t)d;
        }
    }
    if (discard) {
        PyLongWriter_Discard(w);
        Py_RETURN_NONE;
    }
    return PyLongWriter_Finish(w);
}

static PyObject *
strtol_(PyObject *m, PyObject *args)
{
    const char *s;
    int base;
    if (!PyArg_ParseTuple(args, "yi", &s, &base)) {
        return NULL;
    }
    char *end;
    errno = 0;
    long l = PyOS_strtol(s, &end, base);
    int e1 = errno;
    errno = 0;
    unsigned long ul = PyOS_strtoul(s, &end, base);
    int e2 = errno;
    return Py_BuildValue("(likin)", l, e1 != 0, ul, e2 != 0, (Py_ssize_t)(end - s));
}

/* --- float ------------------------------------------------------------- */

static PyObject *
float_as_double(PyObject *m, PyObject *o)
{
    double v = PyFloat_AsDouble(o);
    ERRCHECK(v == -1.0);
    return PyFloat_FromDouble(v);
}

static PyObject *
float_from_string(PyObject *m, PyObject *o)
{
    return PyFloat_FromString(o);
}

static PyObject *
float_info(PyObject *m, PyObject *unused)
{
    return Py_BuildValue("(ddN)", PyFloat_GetMax(), PyFloat_GetMin(), PyFloat_GetInfo());
}

static PyObject *
float_pack(PyObject *m, PyObject *args)
{
    double x;
    int size, le;
    if (!PyArg_ParseTuple(args, "dii", &x, &size, &le)) {
        return NULL;
    }
    char buffer[8];
    memset(buffer, 0, sizeof buffer);
    int r;
    switch (size) {
    case 2: r = PyFloat_Pack2(x, buffer, le); break;
    case 4: r = PyFloat_Pack4(x, buffer, le); break;
    default: r = PyFloat_Pack8(x, buffer, le); break;
    }
    if (r < 0) {
        return NULL;
    }
    double back;
    switch (size) {
    case 2: back = PyFloat_Unpack2(buffer, le); break;
    case 4: back = PyFloat_Unpack4(buffer, le); break;
    default: back = PyFloat_Unpack8(buffer, le); break;
    }
    return Py_BuildValue("(y#d)", buffer, (Py_ssize_t)size, back);
}

static PyObject *
float_unpack(PyObject *m, PyObject *args)
{
    const char *s;
    Py_ssize_t n;
    int le;
    if (!PyArg_ParseTuple(args, "y#i", &s, &n, &le)) {
        return NULL;
    }
    double r;
    switch (n) {
    case 2: r = PyFloat_Unpack2(s, le); break;
    case 4: r = PyFloat_Unpack4(s, le); break;
    default: r = PyFloat_Unpack8(s, le); break;
    }
    ERRCHECK(r == -1.0);
    return PyFloat_FromDouble(r);
}

static PyObject *
float_field(PyObject *m, PyObject *o)
{
    if (!PyFloat_Check(o)) {
        Py_RETURN_NONE;
    }
    return PyFloat_FromDouble(PyFloat_AS_DOUBLE(o));
}

/* --- complex ------------------------------------------------------------ */

static PyObject *
complex_parts(PyObject *m, PyObject *o)
{
    double re = PyComplex_RealAsDouble(o);
    if (re == -1.0 && PyErr_Occurred()) {
        return NULL;
    }
    double im = PyComplex_ImagAsDouble(o);
    if (im == -1.0 && PyErr_Occurred()) {
        return NULL;
    }
    Py_complex c = PyComplex_AsCComplex(o);
    if (c.real == -1.0 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *field = Py_None;
    if (PyComplex_Check(o)) {
        field = PyComplex_FromCComplex(((PyComplexObject *)o)->cval);
    }
    else {
        Py_INCREF(field);
    }
    return Py_BuildValue("(dddd(N))", re, im, c.real, c.imag, field);
}

static PyObject *
complex_new(PyObject *m, PyObject *args)
{
    double re, im;
    if (!PyArg_ParseTuple(args, "dd", &re, &im)) {
        return NULL;
    }
    return PyComplex_FromDoubles(re, im);
}

static PyObject *
complex_arith(PyObject *m, PyObject *args)
{
    Py_complex a, b, r;
    const char *op;
    if (!PyArg_ParseTuple(args, "sDD", &op, &a, &b)) {
        return NULL;
    }
    errno = 0;
    _Py_COMP_DIAG_PUSH
    _Py_COMP_DIAG_IGNORE_DEPR_DECLS
    if (strcmp(op, "sum") == 0) r = _Py_c_sum(a, b);
    else if (strcmp(op, "diff") == 0) r = _Py_c_diff(a, b);
    else if (strcmp(op, "neg") == 0) r = _Py_c_neg(a);
    else if (strcmp(op, "prod") == 0) r = _Py_c_prod(a, b);
    else if (strcmp(op, "quot") == 0) r = _Py_c_quot(a, b);
    else if (strcmp(op, "pow") == 0) r = _Py_c_pow(a, b);
    else { r.real = _Py_c_abs(a); r.imag = 0.0; }
    _Py_COMP_DIAG_POP
    int e = errno;
    return Py_BuildValue("(ddi)", r.real, r.imag, e == EDOM ? 1 : e == ERANGE ? 2 : e);
}

/* --- bool, hash, strtod -------------------------------------------------- */

static PyObject *
bool_from_long(PyObject *m, PyObject *o)
{
    return PyBool_FromLong(PyLong_AsLong(o));
}

static PyObject *
hash_double(PyObject *m, PyObject *args)
{
    double v;
    PyObject *inst;
    if (!PyArg_ParseTuple(args, "dO", &v, &inst)) {
        return NULL;
    }
    return PyLong_FromSsize_t(_Py_HashDouble(inst == Py_None ? NULL : inst, v));
}

static PyObject *
string_to_double(PyObject *m, PyObject *args)
{
    const char *s;
    int use_end, use_exc;
    if (!PyArg_ParseTuple(args, "ypp", &s, &use_end, &use_exc)) {
        return NULL;
    }
    char *end = NULL;
    double r = PyOS_string_to_double(s, use_end ? &end : NULL, use_exc ? PyExc_OverflowError : NULL);
    if (r == -1.0 && PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(dn)", r, use_end ? (Py_ssize_t)(end - s) : (Py_ssize_t)-1);
}

static PyObject *
double_to_string(PyObject *m, PyObject *args)
{
    double v;
    int code, precision, flags;
    if (!PyArg_ParseTuple(args, "dCii", &v, &code, &precision, &flags)) {
        return NULL;
    }
    int type = -1;
    char *s = PyOS_double_to_string(v, (char)code, precision, flags, &type);
    if (s == NULL) {
        return NULL;
    }
    PyObject *r = Py_BuildValue("(si)", s, type);
    PyMem_Free(s);
    return r;
}

/* --- PyNumber ------------------------------------------------------------ */

typedef PyObject *(*binaryfunc_t)(PyObject *, PyObject *);

static const struct {
    const char *name;
    binaryfunc_t func;
} BINARY[] = {
    {"Add", PyNumber_Add}, {"Subtract", PyNumber_Subtract}, {"Multiply", PyNumber_Multiply},
    {"MatrixMultiply", PyNumber_MatrixMultiply}, {"FloorDivide", PyNumber_FloorDivide},
    {"TrueDivide", PyNumber_TrueDivide}, {"Remainder", PyNumber_Remainder},
    {"Divmod", PyNumber_Divmod}, {"Lshift", PyNumber_Lshift}, {"Rshift", PyNumber_Rshift},
    {"And", PyNumber_And}, {"Xor", PyNumber_Xor}, {"Or", PyNumber_Or},
    {"InPlaceAdd", PyNumber_InPlaceAdd}, {"InPlaceSubtract", PyNumber_InPlaceSubtract},
    {"InPlaceMultiply", PyNumber_InPlaceMultiply},
    {"InPlaceMatrixMultiply", PyNumber_InPlaceMatrixMultiply},
    {"InPlaceFloorDivide", PyNumber_InPlaceFloorDivide},
    {"InPlaceTrueDivide", PyNumber_InPlaceTrueDivide},
    {"InPlaceRemainder", PyNumber_InPlaceRemainder}, {"InPlaceLshift", PyNumber_InPlaceLshift},
    {"InPlaceRshift", PyNumber_InPlaceRshift}, {"InPlaceAnd", PyNumber_InPlaceAnd},
    {"InPlaceXor", PyNumber_InPlaceXor}, {"InPlaceOr", PyNumber_InPlaceOr},
    {NULL, NULL},
};

static PyObject *
binary(PyObject *m, PyObject *args)
{
    const char *name;
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "sOO", &name, &a, &b)) {
        return NULL;
    }
    for (int i = 0; BINARY[i].name; i++) {
        if (strcmp(BINARY[i].name, name) == 0) {
            return BINARY[i].func(a, b);
        }
    }
    PyErr_SetString(PyExc_ValueError, name);
    return NULL;
}

static PyObject *
power(PyObject *m, PyObject *args)
{
    PyObject *a, *b, *c;
    int inplace;
    if (!PyArg_ParseTuple(args, "OOOp", &a, &b, &c, &inplace)) {
        return NULL;
    }
    return inplace ? PyNumber_InPlacePower(a, b, c) : PyNumber_Power(a, b, c);
}

static PyObject *
unary(PyObject *m, PyObject *args)
{
    const char *name;
    PyObject *a;
    if (!PyArg_ParseTuple(args, "sO", &name, &a)) {
        return NULL;
    }
    if (strcmp(name, "Negative") == 0) return PyNumber_Negative(a);
    if (strcmp(name, "Positive") == 0) return PyNumber_Positive(a);
    if (strcmp(name, "Absolute") == 0) return PyNumber_Absolute(a);
    if (strcmp(name, "Invert") == 0) return PyNumber_Invert(a);
    if (strcmp(name, "Index") == 0) return PyNumber_Index(a);
    if (strcmp(name, "Long") == 0) return PyNumber_Long(a);
    if (strcmp(name, "Float") == 0) return PyNumber_Float(a);
    PyErr_SetString(PyExc_ValueError, name);
    return NULL;
}

static PyObject *
to_base(PyObject *m, PyObject *args)
{
    PyObject *a;
    int base;
    if (!PyArg_ParseTuple(args, "Oi", &a, &base)) {
        return NULL;
    }
    return PyNumber_ToBase(a, base);
}

static PyObject *
as_ssize(PyObject *m, PyObject *args)
{
    PyObject *a;
    int which;
    if (!PyArg_ParseTuple(args, "Oi", &a, &which)) {
        return NULL;
    }
    PyObject *exc = which == 0 ? NULL : which == 1 ? PyExc_OverflowError : PyExc_IndexError;
    Py_ssize_t r = PyNumber_AsSsize_t(a, exc);
    ERRCHECK(r == -1);
    return PyLong_FromSsize_t(r);
}

static PyObject *
checks(PyObject *m, PyObject *a)
{
    return Py_BuildValue("(ii)", PyNumber_Check(a), PyIndex_Check(a));
}

static PyObject *
null_args(PyObject *m, PyObject *which_obj)
{
    long which = PyLong_AsLong(which_obj);
    PyObject *r = NULL;
    switch (which) {
    case 0: r = PyNumber_Index(NULL); break;
    case 1: r = PyNumber_Long(NULL); break;
    case 2: r = PyNumber_Float(NULL); break;
    case 3: r = PyLong_FromLong(PyLong_AsLong(NULL)); break;
    case 4: r = PyFloat_FromDouble(PyFloat_AsDouble(NULL)); break;
    case 6: r = PyNumber_Negative(NULL); break;
    case 9: r = PyLong_FromLongLong(PyLong_AsLongLong(NULL)); break;
    case 10: r = PyLong_FromSsize_t(PyLong_AsSsize_t(NULL)); break;
    case 11: r = PyLong_FromUnsignedLong(PyLong_AsUnsignedLong(NULL)); break;
    case 12: r = PyLong_FromSsize_t(PyNumber_AsSsize_t(NULL, NULL)); break;
    case 13: r = PyFloat_FromDouble(PyLong_AsDouble(NULL)); break;
    case 15: r = PyNumber_ToBase(NULL, 10); break;
    default: Py_RETURN_NONE;
    }
    if (PyErr_Occurred()) {
        PyObject *exc = PyErr_GetRaisedException();
        Py_XDECREF(r);
        PyObject *text = PyObject_Repr(exc);
        Py_DECREF(exc);
        return text;
    }
    if (r == NULL) {
        return PyUnicode_FromString("NULL without error");
    }
    return r;
}

static PyMethodDef methods[] = {
    {"as_long", as_long, METH_O, NULL},
    {"as_long_and_overflow", as_long_and_overflow, METH_O, NULL},
    {"as_longlong_and_overflow", as_longlong_and_overflow, METH_O, NULL},
    {"as_unsigned_long", as_unsigned_long, METH_O, NULL},
    {"as_unsigned_long_mask", as_unsigned_long_mask, METH_O, NULL},
    {"as_longlong", as_longlong, METH_O, NULL},
    {"as_unsigned_longlong", as_unsigned_longlong, METH_O, NULL},
    {"as_unsigned_longlong_mask", as_unsigned_longlong_mask, METH_O, NULL},
    {"as_ssize_t", as_ssize_t, METH_O, NULL},
    {"as_size_t", as_size_t, METH_O, NULL},
    {"as_int", as_int, METH_O, NULL},
    {"as_double", as_double, METH_O, NULL},
    {"as_void_ptr", as_void_ptr, METH_O, NULL},
    {"fixed_width", fixed_width, METH_O, NULL},
    {"from_double", from_double, METH_O, NULL},
    {"from_string", from_string, METH_VARARGS, NULL},
    {"from_unicode", from_unicode, METH_VARARGS, NULL},
    {"as_native_bytes", as_native_bytes, METH_VARARGS, NULL},
    {"from_native_bytes", from_native_bytes, METH_VARARGS, NULL},
    {"byte_array", byte_array, METH_VARARGS, NULL},
    {"signs", signs, METH_O, NULL},
    {"sign_error", sign_error, METH_O, NULL},
    {"compact", compact, METH_O, NULL},
    {"copy", copy, METH_O, NULL},
    {"long_info", long_info, METH_NOARGS, NULL},
    {"export", export, METH_O, NULL},
    {"writer", writer, METH_VARARGS, NULL},
    {"strtol", strtol_, METH_VARARGS, NULL},
    {"float_as_double", float_as_double, METH_O, NULL},
    {"float_from_string", float_from_string, METH_O, NULL},
    {"float_info", float_info, METH_NOARGS, NULL},
    {"float_pack", float_pack, METH_VARARGS, NULL},
    {"float_unpack", float_unpack, METH_VARARGS, NULL},
    {"float_field", float_field, METH_O, NULL},
    {"complex_parts", complex_parts, METH_O, NULL},
    {"complex_new", complex_new, METH_VARARGS, NULL},
    {"complex_arith", complex_arith, METH_VARARGS, NULL},
    {"bool_from_long", bool_from_long, METH_O, NULL},
    {"hash_double", hash_double, METH_VARARGS, NULL},
    {"string_to_double", string_to_double, METH_VARARGS, NULL},
    {"double_to_string", double_to_string, METH_VARARGS, NULL},
    {"binary", binary, METH_VARARGS, NULL},
    {"power", power, METH_VARARGS, NULL},
    {"unary", unary, METH_VARARGS, NULL},
    {"to_base", to_base, METH_VARARGS, NULL},
    {"as_ssize", as_ssize, METH_VARARGS, NULL},
    {"checks", checks, METH_O, NULL},
    {"null_args", null_args, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_numbers", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_numbers(void)
{
    PyObject *m = PyModule_Create(&module);
    if (m != NULL && t_numbers_add_stock_longs(m) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
