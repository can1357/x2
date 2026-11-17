/* The text and buffer C API (contract area W12): str, codecs, bytes, bytearray, the buffer
   protocol, memoryviews and capsules.  Thin wrappers let the run script call each function
   with arbitrary arguments; results with an exception set, or NULL without one, are reported
   as strings.  The module attribute NULL stands for a NULL argument. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>
#include <wchar.h>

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
            return PyUnicode_FromFormat("<%lld with exception set>", rc);
        }
        return NULL;
    }
    return PyLong_FromLongLong(rc);
}

/* An optional C string from a bytes argument (None -> NULL). */
static const char *
opt_cstr(PyObject *o)
{
    return o == Py_None ? NULL : PyBytes_AsString(o);
}

/* ---- str ---- */

static PyObject *
u_info(PyObject *self, PyObject *s)
{
    Py_ssize_t n = PyUnicode_GetLength(s);
    if (n < 0) {
        return NULL;
    }
    Py_UCS4 first = n ? PyUnicode_ReadChar(s, 0) : 0;
    Py_UCS4 last = n ? PyUnicode_READ(PyUnicode_KIND(s), PyUnicode_DATA(s), n - 1) : 0;
    Py_ssize_t size;
    const char *utf8 = PyUnicode_AsUTF8AndSize(s, &size);
    if (utf8 == NULL) {
        return NULL;
    }
    return Py_BuildValue("(nik k y# i)", n, (int)PyUnicode_KIND(s), (unsigned long)first,
                         (unsigned long)last, utf8, size, (int)PyUnicode_IS_ASCII(s));
}

static PyObject *
u_length(PyObject *self, PyObject *s)
{
    return int_result(PyUnicode_GetLength(A(s)));
}

static PyObject *
u_asutf8(PyObject *self, PyObject *s)
{
    const char *r = PyUnicode_AsUTF8(A(s));
    return r ? PyBytes_FromString(r) : NULL;
}

static PyObject *
u_from_string_and_size(PyObject *self, PyObject *args)
{
    PyObject *b;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "On", &b, &n)) {
        return NULL;
    }
    return obj_result(PyUnicode_FromStringAndSize(opt_cstr(b), n));
}

static PyObject *
u_new_fill(PyObject *self, PyObject *args)
{
    Py_ssize_t n;
    unsigned long maxchar, fill;
    if (!PyArg_ParseTuple(args, "nkk", &n, &maxchar, &fill)) {
        return NULL;
    }
    PyObject *u = PyUnicode_New(n, (Py_UCS4)maxchar);
    if (u == NULL) {
        return NULL;
    }
    Py_ssize_t done = PyUnicode_Fill(u, 0, n, (Py_UCS4)fill);
    if (done < 0) {
        Py_DECREF(u);
        return NULL;
    }
    return obj_result(u);
}

static PyObject *
u_write_char(PyObject *self, PyObject *args)
{
    Py_ssize_t n, index;
    unsigned long ch;
    if (!PyArg_ParseTuple(args, "nnk", &n, &index, &ch)) {
        return NULL;
    }
    PyObject *u = PyUnicode_New(n, 127);
    if (u == NULL) {
        return NULL;
    }
    PyUnicode_Fill(u, 0, n, 'a');
    if (PyUnicode_WriteChar(u, index, (Py_UCS4)ch) < 0) {
        Py_DECREF(u);
        return NULL;
    }
    return u;
}

static PyObject *
u_write_shared(PyObject *self, PyObject *s)
{
    return int_result(PyUnicode_WriteChar(s, 0, 'z'));
}

static PyObject *
u_copy_characters(PyObject *self, PyObject *args)
{
    Py_ssize_t n, to, from, how_many;
    unsigned long maxchar;
    PyObject *src;
    if (!PyArg_ParseTuple(args, "nknOnn", &n, &maxchar, &to, &src, &from, &how_many)) {
        return NULL;
    }
    PyObject *u = PyUnicode_New(n, (Py_UCS4)maxchar);
    if (u == NULL) {
        return NULL;
    }
    PyUnicode_Fill(u, 0, n, '.');
    Py_ssize_t done = PyUnicode_CopyCharacters(u, to, src, from, how_many);
    if (done < 0) {
        Py_DECREF(u);
        return NULL;
    }
    return Py_BuildValue("(nN)", done, u);
}

static PyObject *
u_from_kind_and_data(PyObject *self, PyObject *args)
{
    int kind;
    Py_buffer data;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "iy*n", &kind, &data, &n)) {
        return NULL;
    }
    PyObject *r = PyUnicode_FromKindAndData(kind, data.buf, n);
    PyBuffer_Release(&data);
    return obj_result(r);
}

static PyObject *
u_from_ordinal(PyObject *self, PyObject *arg)
{
    return obj_result(PyUnicode_FromOrdinal((int)PyLong_AsLong(arg)));
}

static PyObject *
u_from_object(PyObject *self, PyObject *arg)
{
    return obj_result(PyUnicode_FromObject(A(arg)));
}

static PyObject *
u_from_encoded(PyObject *self, PyObject *args)
{
    PyObject *o, *enc, *err;
    if (!PyArg_ParseTuple(args, "OOO", &o, &enc, &err)) {
        return NULL;
    }
    return obj_result(PyUnicode_FromEncodedObject(o, opt_cstr(enc), opt_cstr(err)));
}

static PyObject *
u_binary(PyObject *self, PyObject *args)
{
    const char *op;
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "sOO", &op, &a, &b)) {
        return NULL;
    }
    a = A(a);
    b = A(b);
    if (!strcmp(op, "concat")) {
        return obj_result(PyUnicode_Concat(a, b));
    }
    if (!strcmp(op, "compare")) {
        return int_result(PyUnicode_Compare(a, b));
    }
    if (!strcmp(op, "equal")) {
        return int_result(PyUnicode_Equal(a, b));
    }
    if (!strcmp(op, "contains")) {
        return int_result(PyUnicode_Contains(a, b));
    }
    if (!strcmp(op, "join")) {
        return obj_result(PyUnicode_Join(a, b));
    }
    if (!strcmp(op, "split")) {
        return obj_result(PyUnicode_Split(a, b, -1));
    }
    if (!strcmp(op, "rsplit")) {
        return obj_result(PyUnicode_RSplit(a, b, 1));
    }
    if (!strcmp(op, "partition")) {
        return obj_result(PyUnicode_Partition(a, b));
    }
    if (!strcmp(op, "rpartition")) {
        return obj_result(PyUnicode_RPartition(a, b));
    }
    if (!strcmp(op, "count")) {
        return int_result(PyUnicode_Count(a, b, 0, PY_SSIZE_T_MAX));
    }
    if (!strcmp(op, "find")) {
        return int_result(PyUnicode_Find(a, b, 0, PY_SSIZE_T_MAX, 1));
    }
    if (!strcmp(op, "rfind")) {
        return int_result(PyUnicode_Find(a, b, 0, PY_SSIZE_T_MAX, -1));
    }
    if (!strcmp(op, "startswith")) {
        return int_result(PyUnicode_Tailmatch(a, b, 0, PY_SSIZE_T_MAX, -1));
    }
    if (!strcmp(op, "endswith")) {
        return int_result(PyUnicode_Tailmatch(a, b, 0, PY_SSIZE_T_MAX, 1));
    }
    if (!strcmp(op, "format")) {
        return obj_result(PyUnicode_Format(a, b));
    }
    if (!strcmp(op, "richcompare")) {
        return obj_result(PyUnicode_RichCompare(a, b, Py_LT));
    }
    if (!strcmp(op, "equal_utf8")) {
        return int_result(PyUnicode_EqualToUTF8(a, PyBytes_AsString(b)));
    }
    if (!strcmp(op, "compare_ascii")) {
        return int_result(PyUnicode_CompareWithASCIIString(a, PyBytes_AsString(b)));
    }
    PyErr_SetString(PyExc_ValueError, op);
    return NULL;
}

static PyObject *
u_replace(PyObject *self, PyObject *args)
{
    PyObject *s, *a, *b;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "OOOn", &s, &a, &b, &n)) {
        return NULL;
    }
    return obj_result(PyUnicode_Replace(s, a, b, n));
}

static PyObject *
u_substring(PyObject *self, PyObject *args)
{
    PyObject *s;
    Py_ssize_t start, end;
    if (!PyArg_ParseTuple(args, "Onn", &s, &start, &end)) {
        return NULL;
    }
    return obj_result(PyUnicode_Substring(s, start, end));
}

static PyObject *
u_splitlines(PyObject *self, PyObject *args)
{
    PyObject *s;
    int keep;
    if (!PyArg_ParseTuple(args, "Oi", &s, &keep)) {
        return NULL;
    }
    return obj_result(PyUnicode_Splitlines(s, keep));
}

static PyObject *
u_as_ucs4(PyObject *self, PyObject *args)
{
    PyObject *s;
    Py_ssize_t buflen;
    int copy_null;
    if (!PyArg_ParseTuple(args, "Oni", &s, &buflen, &copy_null)) {
        return NULL;
    }
    Py_UCS4 buffer[16];
    for (int i = 0; i < 16; i++) {
        buffer[i] = 0x2a;
    }
    if (PyUnicode_AsUCS4(s, buffer, buflen, copy_null) == NULL) {
        return NULL;
    }
    PyObject *list = PyList_New(0);
    for (int i = 0; i < 8; i++) {
        PyObject *v = PyLong_FromUnsignedLong(buffer[i]);
        PyList_Append(list, v);
        Py_DECREF(v);
    }
    return list;
}

static PyObject *
u_wide_roundtrip(PyObject *self, PyObject *s)
{
    Py_ssize_t size;
    wchar_t *w = PyUnicode_AsWideCharString(s, &size);
    if (w == NULL) {
        return NULL;
    }
    wchar_t small[3] = {1, 1, 1};
    Py_ssize_t copied = PyUnicode_AsWideChar(s, small, 3);
    PyObject *back = PyUnicode_FromWideChar(w, size);
    PyMem_Free(w);
    if (back == NULL) {
        return NULL;
    }
    return Py_BuildValue("(nnN)", size, copied, back);
}

static PyObject *
u_from_wide(PyObject *self, PyObject *arg)
{
    unsigned long ch = PyLong_AsUnsignedLong(arg);
    wchar_t w[2] = {(wchar_t)ch, 0};
    return obj_result(PyUnicode_FromWideChar(w, -1));
}

static PyObject *
u_codec(PyObject *self, PyObject *args)
{
    const char *op;
    PyObject *o, *errors;
    if (!PyArg_ParseTuple(args, "sOO", &op, &o, &errors)) {
        return NULL;
    }
    const char *e = opt_cstr(errors);
    if (!strcmp(op, "decode_utf8")) {
        return obj_result(PyUnicode_DecodeUTF8(PyBytes_AsString(o), PyBytes_Size(o), e));
    }
    if (!strcmp(op, "decode_utf8_stateful")) {
        Py_ssize_t consumed = -1;
        PyObject *r =
            PyUnicode_DecodeUTF8Stateful(PyBytes_AsString(o), PyBytes_Size(o), e, &consumed);
        return r ? Py_BuildValue("(Nn)", r, consumed) : NULL;
    }
    if (!strcmp(op, "decode_latin1")) {
        return obj_result(PyUnicode_DecodeLatin1(PyBytes_AsString(o), PyBytes_Size(o), e));
    }
    if (!strcmp(op, "decode_ascii")) {
        return obj_result(PyUnicode_DecodeASCII(PyBytes_AsString(o), PyBytes_Size(o), e));
    }
    if (!strcmp(op, "decode_utf16")) {
        int order = 0;
        PyObject *r = PyUnicode_DecodeUTF16(PyBytes_AsString(o), PyBytes_Size(o), e, &order);
        return r ? Py_BuildValue("(Ni)", r, order) : NULL;
    }
    if (!strcmp(op, "decode_utf32")) {
        return obj_result(PyUnicode_DecodeUTF32(PyBytes_AsString(o), PyBytes_Size(o), e, NULL));
    }
    if (!strcmp(op, "decode_escape")) {
        return obj_result(
            PyUnicode_DecodeUnicodeEscape(PyBytes_AsString(o), PyBytes_Size(o), e));
    }
    if (!strcmp(op, "decode_raw_escape")) {
        return obj_result(
            PyUnicode_DecodeRawUnicodeEscape(PyBytes_AsString(o), PyBytes_Size(o), e));
    }
    if (!strcmp(op, "utf8")) {
        return obj_result(PyUnicode_AsUTF8String(A(o)));
    }
    if (!strcmp(op, "latin1")) {
        return obj_result(PyUnicode_AsLatin1String(A(o)));
    }
    if (!strcmp(op, "ascii")) {
        return obj_result(PyUnicode_AsASCIIString(A(o)));
    }
    if (!strcmp(op, "utf16")) {
        return obj_result(PyUnicode_AsUTF16String(A(o)));
    }
    if (!strcmp(op, "utf32")) {
        return obj_result(PyUnicode_AsUTF32String(A(o)));
    }
    if (!strcmp(op, "escape")) {
        return obj_result(PyUnicode_AsUnicodeEscapeString(A(o)));
    }
    if (!strcmp(op, "raw_escape")) {
        return obj_result(PyUnicode_AsRawUnicodeEscapeString(A(o)));
    }
    if (!strcmp(op, "decode_locale")) {
        return obj_result(PyUnicode_DecodeLocale(PyBytes_AsString(o), e));
    }
    if (!strcmp(op, "encode_locale")) {
        return obj_result(PyUnicode_EncodeLocale(o, e));
    }
    if (!strcmp(op, "decode_fs")) {
        return obj_result(PyUnicode_DecodeFSDefault(PyBytes_AsString(o)));
    }
    if (!strcmp(op, "encode_fs")) {
        return obj_result(PyUnicode_EncodeFSDefault(o));
    }
    PyErr_SetString(PyExc_ValueError, op);
    return NULL;
}

static PyObject *
u_encoded(PyObject *self, PyObject *args)
{
    PyObject *s, *enc, *err;
    if (!PyArg_ParseTuple(args, "OOO", &s, &enc, &err)) {
        return NULL;
    }
    return obj_result(PyUnicode_AsEncodedString(s, opt_cstr(enc), opt_cstr(err)));
}

static PyObject *
u_decode(PyObject *self, PyObject *args)
{
    PyObject *b, *enc, *err;
    if (!PyArg_ParseTuple(args, "OOO", &b, &enc, &err)) {
        return NULL;
    }
    return obj_result(
        PyUnicode_Decode(PyBytes_AsString(b), PyBytes_Size(b), opt_cstr(enc), opt_cstr(err)));
}

static PyObject *
u_fs(PyObject *self, PyObject *args)
{
    const char *which;
    PyObject *o;
    if (!PyArg_ParseTuple(args, "sO", &which, &o)) {
        return NULL;
    }
    PyObject *result = NULL;
    int rc = !strcmp(which, "converter") ? PyUnicode_FSConverter(o, &result)
                                         : PyUnicode_FSDecoder(o, &result);
    if (rc == 0) {
        return NULL;
    }
    return Py_BuildValue("(iN)", rc, result);
}

static PyObject *
u_intern(PyObject *self, PyObject *arg)
{
    PyObject *a = PyUnicode_InternFromString(PyBytes_AsString(arg));
    PyObject *b = PyUnicode_FromString(PyBytes_AsString(arg));
    if (a == NULL || b == NULL) {
        Py_XDECREF(a);
        Py_XDECREF(b);
        return NULL;
    }
    PyUnicode_InternInPlace(&b);
    PyObject *r = PyBool_FromLong(a == b);
    Py_DECREF(a);
    Py_DECREF(b);
    return r;
}

static PyObject *
u_codec_registry(PyObject *self, PyObject *args)
{
    const char *op, *name;
    if (!PyArg_ParseTuple(args, "ss", &op, &name)) {
        return NULL;
    }
    if (!strcmp(op, "known")) {
        return int_result(PyCodec_KnownEncoding(name));
    }
    if (!strcmp(op, "error")) {
        PyObject *h = PyCodec_LookupError(name);
        if (h == NULL) {
            return NULL;
        }
        Py_DECREF(h);
        return Py_NewRef(Py_True);
    }
    if (!strcmp(op, "encode")) {
        return obj_result(PyCodec_Encode(PyUnicode_FromString("abc"), name, NULL));
    }
    if (!strcmp(op, "text_encode")) {
        PyObject *s = PyUnicode_FromString("abc");
        PyObject *r = PyUnicode_AsEncodedString(s, name, NULL);
        Py_DECREF(s);
        return obj_result(r);
    }
    PyErr_SetString(PyExc_ValueError, op);
    return NULL;
}

/* PyUnicodeWriter: ops is a list of tuples (kind, args...). */
static PyObject *
u_writer(PyObject *self, PyObject *ops)
{
    PyUnicodeWriter *w = PyUnicodeWriter_Create(0);
    if (w == NULL) {
        return NULL;
    }
    Py_ssize_t n = PyList_Size(ops);
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *op = PyList_GetItem(ops, i);
        const char *kind = PyUnicode_AsUTF8(PyTuple_GetItem(op, 0));
        PyObject *arg = PyTuple_GetItem(op, 1);
        int rc;
        if (!strcmp(kind, "char")) {
            rc = PyUnicodeWriter_WriteChar(w, (Py_UCS4)PyLong_AsUnsignedLong(arg));
        }
        else if (!strcmp(kind, "str")) {
            rc = PyUnicodeWriter_WriteStr(w, arg);
        }
        else if (!strcmp(kind, "repr")) {
            rc = PyUnicodeWriter_WriteRepr(w, arg);
        }
        else if (!strcmp(kind, "utf8")) {
            rc = PyUnicodeWriter_WriteUTF8(w, PyBytes_AsString(arg), PyBytes_Size(arg));
        }
        else if (!strcmp(kind, "ascii")) {
            rc = PyUnicodeWriter_WriteASCII(w, PyBytes_AsString(arg), PyBytes_Size(arg));
        }
        else if (!strcmp(kind, "substring")) {
            rc = PyUnicodeWriter_WriteSubstring(w, arg, PyLong_AsSsize_t(PyTuple_GetItem(op, 2)),
                                                PyLong_AsSsize_t(PyTuple_GetItem(op, 3)));
        }
        else if (!strcmp(kind, "ucs4")) {
            Py_UCS4 buf[8];
            Py_ssize_t len = PyUnicode_GetLength(arg);
            PyUnicode_AsUCS4(arg, buf, 8, 0);
            rc = PyUnicodeWriter_WriteUCS4(w, buf, len);
        }
        else if (!strcmp(kind, "wide")) {
            wchar_t buf[8];
            Py_ssize_t len = PyUnicode_AsWideChar(arg, buf, 8);
            rc = PyUnicodeWriter_WriteWideChar(w, buf, len);
        }
        else if (!strcmp(kind, "decode")) {
            Py_ssize_t consumed = 0;
            rc = PyUnicodeWriter_DecodeUTF8Stateful(w, PyBytes_AsString(arg), PyBytes_Size(arg),
                                                    "replace", &consumed);
        }
        else if (!strcmp(kind, "format")) {
            rc = PyUnicodeWriter_Format(w, "<%d|%s>", (int)PyLong_AsLong(arg), "fmt");
        }
        else {
            PyErr_SetString(PyExc_ValueError, kind);
            rc = -1;
        }
        if (rc < 0) {
            PyUnicodeWriter_Discard(w);
            return NULL;
        }
    }
    return obj_result(PyUnicodeWriter_Finish(w));
}

/* ---- bytes / bytearray ---- */

static PyObject *
b_from_string_and_size(PyObject *self, PyObject *args)
{
    PyObject *b;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "On", &b, &n)) {
        return NULL;
    }
    if (b == Py_None) {
        PyObject *r = PyBytes_FromStringAndSize(NULL, n);
        if (r != NULL) {
            memset(PyBytes_AS_STRING(r), 'q', n);
        }
        return obj_result(r);
    }
    return obj_result(PyBytes_FromStringAndSize(PyBytes_AsString(b), n));
}

static PyObject *
b_info(PyObject *self, PyObject *o)
{
    char *s;
    Py_ssize_t n;
    if (PyBytes_AsStringAndSize(o, &s, &n) < 0) {
        return NULL;
    }
    return Py_BuildValue("(nnii)", n, PyBytes_GET_SIZE(o), (int)s[n], (int)(s == PyBytes_AS_STRING(o)));
}

static PyObject *
b_as_string_nul(PyObject *self, PyObject *o)
{
    char *s;
    if (PyBytes_AsStringAndSize(o, &s, NULL) < 0) {
        return NULL;
    }
    return PyBytes_FromString(s);
}

static PyObject *
b_binary(PyObject *self, PyObject *args)
{
    const char *op;
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "sOO", &op, &a, &b)) {
        return NULL;
    }
    a = A(a);
    b = A(b);
    if (!strcmp(op, "concat")) {
        Py_XINCREF(a);
        PyBytes_Concat(&a, b);
        return obj_result(a);
    }
    if (!strcmp(op, "join")) {
        return obj_result(PyBytes_Join(a, b));
    }
    if (!strcmp(op, "repr")) {
        return obj_result(PyBytes_Repr(a, PyObject_IsTrue(b)));
    }
    if (!strcmp(op, "from_object")) {
        return obj_result(PyBytes_FromObject(a));
    }
    if (!strcmp(op, "decode_escape")) {
        return obj_result(PyBytes_DecodeEscape(PyBytes_AsString(a), PyBytes_Size(a), NULL, 0, NULL));
    }
    if (!strcmp(op, "ba_concat")) {
        return obj_result(PyByteArray_Concat(a, b));
    }
    if (!strcmp(op, "ba_from_object")) {
        return obj_result(PyByteArray_FromObject(a));
    }
    PyErr_SetString(PyExc_ValueError, op);
    return NULL;
}

static PyObject *
b_resize(PyObject *self, PyObject *args)
{
    PyObject *b;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "Sn", &b, &n)) {
        return NULL;
    }
    PyObject *fresh = PyBytes_FromStringAndSize(PyBytes_AS_STRING(b), PyBytes_GET_SIZE(b));
    if (fresh == NULL) {
        return NULL;
    }
    if (_PyBytes_Resize(&fresh, n) < 0) {
        return NULL;
    }
    return fresh;
}

static PyObject *
b_writer(PyObject *self, PyObject *args)
{
    Py_ssize_t size;
    PyObject *chunks;
    if (!PyArg_ParseTuple(args, "nO", &size, &chunks)) {
        return NULL;
    }
    PyBytesWriter *w = PyBytesWriter_Create(size);
    if (w == NULL) {
        return NULL;
    }
    memset(PyBytesWriter_GetData(w), '-', size);
    Py_ssize_t n = PyList_Size(chunks);
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *c = PyList_GetItem(chunks, i);
        int rc;
        if (PyLong_Check(c)) {
            rc = PyBytesWriter_Format(w, "[%ld]", PyLong_AsLong(c));
        }
        else {
            rc = PyBytesWriter_WriteBytes(w, PyBytes_AsString(c), PyBytes_Size(c));
        }
        if (rc < 0) {
            PyBytesWriter_Discard(w);
            return NULL;
        }
    }
    Py_ssize_t final = PyBytesWriter_GetSize(w);
    return Py_BuildValue("(nN)", final, PyBytesWriter_Finish(w));
}

static PyObject *
ba_ops(PyObject *self, PyObject *args)
{
    PyObject *b;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "On", &b, &n)) {
        return NULL;
    }
    PyObject *ba = PyByteArray_FromStringAndSize(b == Py_None ? NULL : PyBytes_AsString(b), n);
    if (ba == NULL) {
        return NULL;
    }
    if (b == Py_None) {
        memset(PyByteArray_AS_STRING(ba), 'z', n);
    }
    else {
        PyByteArray_AsString(ba)[0] = 'X';
    }
    if (PyByteArray_Resize(ba, n + 2) < 0) {
        Py_DECREF(ba);
        return NULL;
    }
    PyByteArray_AS_STRING(ba)[n] = '!';
    PyByteArray_AS_STRING(ba)[n + 1] = '?';
    return Py_BuildValue("(nN)", PyByteArray_Size(ba), ba);
}

static PyObject *
ba_resize(PyObject *self, PyObject *args)
{
    PyObject *ba;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "On", &ba, &n)) {
        return NULL;
    }
    return int_result(PyByteArray_Resize(ba, n));
}

/* ---- buffers ---- */

static PyObject *
describe(Py_buffer *view)
{
    PyObject *shape = PyList_New(0), *strides = PyList_New(0);
    for (int i = 0; i < view->ndim; i++) {
        if (view->shape) {
            PyObject *v = PyLong_FromSsize_t(view->shape[i]);
            PyList_Append(shape, v);
            Py_DECREF(v);
        }
        if (view->strides) {
            PyObject *v = PyLong_FromSsize_t(view->strides[i]);
            PyList_Append(strides, v);
            Py_DECREF(v);
        }
    }
    PyObject *data = PyBytes_FromStringAndSize(NULL, view->len);
    if (PyBuffer_ToContiguous(PyBytes_AS_STRING(data), view, view->len, 'C') < 0) {
        Py_DECREF(data);
        Py_DECREF(shape);
        Py_DECREF(strides);
        return NULL;
    }
    return Py_BuildValue("(nniizNN(iii)Ni)", view->len, view->itemsize, view->readonly, view->ndim,
                         view->format, shape, strides, PyBuffer_IsContiguous(view, 'C'),
                         PyBuffer_IsContiguous(view, 'F'), PyBuffer_IsContiguous(view, 'A'),
                         data, view->obj != NULL);
}

static PyObject *
buf_get(PyObject *self, PyObject *args)
{
    PyObject *o;
    int flags;
    if (!PyArg_ParseTuple(args, "Oi", &o, &flags)) {
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(o, &view, flags) < 0) {
        return NULL;
    }
    PyObject *r = describe(&view);
    PyBuffer_Release(&view);
    return r;
}

static PyObject *
buf_check(PyObject *self, PyObject *o)
{
    return PyLong_FromLong(PyObject_CheckBuffer(o));
}

static PyObject *
buf_write_first(PyObject *self, PyObject *args)
{
    PyObject *o;
    int value;
    if (!PyArg_ParseTuple(args, "Oi", &o, &value)) {
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(o, &view, PyBUF_WRITABLE) < 0) {
        return NULL;
    }
    ((char *)view.buf)[0] = (char)value;
    PyBuffer_Release(&view);
    Py_RETURN_NONE;
}

static PyObject *
buf_copy_data(PyObject *self, PyObject *args)
{
    PyObject *dest, *src;
    if (!PyArg_ParseTuple(args, "OO", &dest, &src)) {
        return NULL;
    }
    return int_result(PyObject_CopyData(dest, src));
}

static PyObject *
buf_size_from_format(PyObject *self, PyObject *arg)
{
    return int_result(PyBuffer_SizeFromFormat(PyBytes_AsString(arg)));
}

static PyObject *
buf_fill_info(PyObject *self, PyObject *args)
{
    int readonly, flags, null_view;
    if (!PyArg_ParseTuple(args, "iii", &readonly, &flags, &null_view)) {
        return NULL;
    }
    static char storage[4] = "abc";
    Py_buffer view;
    if (PyBuffer_FillInfo(null_view ? NULL : &view, NULL, storage, 3, readonly, flags) < 0) {
        return NULL;
    }
    return describe(&view);
}

static PyObject *
buf_to_contiguous_bad(PyObject *self, PyObject *o)
{
    Py_buffer view;
    if (PyObject_GetBuffer(o, &view, PyBUF_FULL_RO) < 0) {
        return NULL;
    }
    char tmp[1];
    int rc = PyBuffer_ToContiguous(tmp, &view, 0, 'C');
    PyBuffer_Release(&view);
    return int_result(rc);
}

static PyObject *
buf_fill_strides(PyObject *self, PyObject *arg)
{
    Py_ssize_t shape[3] = {2, 3, 4}, strides[3];
    PyBuffer_FillContiguousStrides(3, shape, strides, 2, PyUnicode_AsUTF8(arg)[0]);
    return Py_BuildValue("(nnn)", strides[0], strides[1], strides[2]);
}

/* ---- memoryview ---- */

static char raw_memory[8] = "rawdata";

static PyObject *
mv_from_object(PyObject *self, PyObject *o)
{
    PyObject *mv = PyMemoryView_FromObject(A(o));
    if (mv == NULL) {
        return NULL;
    }
    Py_buffer *view = PyMemoryView_GET_BUFFER(mv);
    PyObject *r = Py_BuildValue("(nnisi)", view->len, view->itemsize, view->readonly,
                                view->format, view->obj == o);
    Py_DECREF(mv);
    return r;
}

static PyObject *
mv_from_memory(PyObject *self, PyObject *arg)
{
    int flags = (int)PyLong_AsLong(arg);
    PyObject *mv = PyMemoryView_FromMemory(raw_memory, 7, flags);
    if (mv == NULL) {
        return NULL;
    }
    PyObject *r = Py_BuildValue("(Oi)", mv, PyMemoryView_GET_BUFFER(mv)->obj == NULL);
    Py_DECREF(mv);
    return r;
}

static PyObject *
mv_raw(PyObject *self, PyObject *unused)
{
    return PyBytes_FromString(raw_memory);
}

static PyObject *
mv_from_buffer(PyObject *self, PyObject *arg)
{
    static short cells[6] = {1, 2, 3, 4, 5, 6};
    static Py_ssize_t shape[2] = {2, 3};
    Py_buffer info = {0};
    info.buf = PyObject_IsTrue(arg) ? (void *)cells : NULL;
    info.len = sizeof(cells);
    info.itemsize = sizeof(short);
    info.readonly = 1;
    info.ndim = 2;
    info.format = "h";
    info.shape = shape;
    return obj_result(PyMemoryView_FromBuffer(&info));
}

static PyObject *
mv_contiguous(PyObject *self, PyObject *args)
{
    PyObject *o;
    int type;
    const char *order;
    if (!PyArg_ParseTuple(args, "Ois", &o, &type, &order)) {
        return NULL;
    }
    PyObject *mv = PyMemoryView_GetContiguous(o, type, order[0]);
    if (mv == NULL) {
        return NULL;
    }
    PyObject *r = PyObject_CallMethod(mv, "tolist", NULL);
    Py_DECREF(mv);
    return r;
}

/* ---- capsules ---- */

static int capsule_payload = 42;
static int destructor_runs = 0;

static void
capsule_destructor(PyObject *capsule)
{
    if (PyCapsule_GetPointer(capsule, PyCapsule_GetName(capsule)) == &capsule_payload) {
        destructor_runs++;
    }
}

static PyObject *
cap_new(PyObject *self, PyObject *args)
{
    PyObject *name;
    int null_pointer, with_destructor;
    if (!PyArg_ParseTuple(args, "Oii", &name, &null_pointer, &with_destructor)) {
        return NULL;
    }
    static char names[4][32];
    static int next = 0;
    const char *n = NULL;
    if (name != Py_None) {
        strncpy(names[next % 4], PyBytes_AsString(name), 31);
        n = names[next++ % 4];
    }
    return obj_result(PyCapsule_New(null_pointer ? NULL : &capsule_payload, n,
                                    with_destructor ? capsule_destructor : NULL));
}

static PyObject *
cap_get(PyObject *self, PyObject *args)
{
    PyObject *c, *name;
    if (!PyArg_ParseTuple(args, "OO", &c, &name)) {
        return NULL;
    }
    void *p = PyCapsule_GetPointer(c, opt_cstr(name));
    if (p == NULL) {
        return NULL;
    }
    return PyLong_FromLong(*(int *)p);
}

static PyObject *
cap_valid(PyObject *self, PyObject *args)
{
    PyObject *c, *name;
    if (!PyArg_ParseTuple(args, "OO", &c, &name)) {
        return NULL;
    }
    return PyLong_FromLong(PyCapsule_IsValid(c, opt_cstr(name)));
}

static PyObject *
cap_fields(PyObject *self, PyObject *c)
{
    static char context = 'k';
    if (PyCapsule_SetContext(c, &context) < 0) {
        return NULL;
    }
    void *ctx = PyCapsule_GetContext(c);
    const char *name = PyCapsule_GetName(c);
    if (name == NULL && PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(iyi)", ctx == &context, name, PyCapsule_GetDestructor(c) != NULL);
}

static PyObject *
cap_errors(PyObject *self, PyObject *c)
{
    PyObject *out = PyList_New(0);
    PyObject *exc;
#define RECORD(expr)                                                     \
    do {                                                                 \
        (void)(expr);                                                    \
        exc = PyErr_GetRaisedException();                                \
        PyObject *s = exc ? PyObject_Str(exc) : PyUnicode_FromString("ok"); \
        PyList_Append(out, s);                                           \
        Py_XDECREF(s);                                                   \
        Py_XDECREF(exc);                                                 \
    } while (0)
    RECORD(PyCapsule_GetPointer(c, "x"));
    RECORD(PyCapsule_GetName(c));
    RECORD(PyCapsule_GetContext(c));
    RECORD(PyCapsule_SetPointer(c, NULL));
    RECORD(PyCapsule_SetPointer(c, &capsule_payload));
    RECORD(PyCapsule_SetName(c, "renamed"));
    RECORD(PyCapsule_SetDestructor(c, NULL));
#undef RECORD
    return out;
}

static PyObject *
cap_import(PyObject *self, PyObject *name)
{
    void *p = PyCapsule_Import(PyBytes_AsString(name), 0);
    if (p == NULL) {
        return NULL;
    }
    Py_RETURN_TRUE;
}

static PyObject *
cap_destructor_runs(PyObject *self, PyObject *unused)
{
    return PyLong_FromLong(destructor_runs);
}

static PyMethodDef methods[] = {
    {"u_info", u_info, METH_O, NULL},
    {"u_length", u_length, METH_O, NULL},
    {"u_asutf8", u_asutf8, METH_O, NULL},
    {"u_from_string_and_size", u_from_string_and_size, METH_VARARGS, NULL},
    {"u_new_fill", u_new_fill, METH_VARARGS, NULL},
    {"u_write_char", u_write_char, METH_VARARGS, NULL},
    {"u_write_shared", u_write_shared, METH_O, NULL},
    {"u_copy_characters", u_copy_characters, METH_VARARGS, NULL},
    {"u_from_kind_and_data", u_from_kind_and_data, METH_VARARGS, NULL},
    {"u_from_ordinal", u_from_ordinal, METH_O, NULL},
    {"u_from_object", u_from_object, METH_O, NULL},
    {"u_from_encoded", u_from_encoded, METH_VARARGS, NULL},
    {"u_binary", u_binary, METH_VARARGS, NULL},
    {"u_replace", u_replace, METH_VARARGS, NULL},
    {"u_substring", u_substring, METH_VARARGS, NULL},
    {"u_splitlines", u_splitlines, METH_VARARGS, NULL},
    {"u_as_ucs4", u_as_ucs4, METH_VARARGS, NULL},
    {"u_wide_roundtrip", u_wide_roundtrip, METH_O, NULL},
    {"u_from_wide", u_from_wide, METH_O, NULL},
    {"u_codec", u_codec, METH_VARARGS, NULL},
    {"u_encoded", u_encoded, METH_VARARGS, NULL},
    {"u_decode", u_decode, METH_VARARGS, NULL},
    {"u_fs", u_fs, METH_VARARGS, NULL},
    {"u_intern", u_intern, METH_O, NULL},
    {"u_codec_registry", u_codec_registry, METH_VARARGS, NULL},
    {"u_writer", u_writer, METH_O, NULL},
    {"b_from_string_and_size", b_from_string_and_size, METH_VARARGS, NULL},
    {"b_info", b_info, METH_O, NULL},
    {"b_as_string_nul", b_as_string_nul, METH_O, NULL},
    {"b_binary", b_binary, METH_VARARGS, NULL},
    {"b_resize", b_resize, METH_VARARGS, NULL},
    {"b_writer", b_writer, METH_VARARGS, NULL},
    {"ba_ops", ba_ops, METH_VARARGS, NULL},
    {"ba_resize", ba_resize, METH_VARARGS, NULL},
    {"buf_get", buf_get, METH_VARARGS, NULL},
    {"buf_check", buf_check, METH_O, NULL},
    {"buf_write_first", buf_write_first, METH_VARARGS, NULL},
    {"buf_copy_data", buf_copy_data, METH_VARARGS, NULL},
    {"buf_size_from_format", buf_size_from_format, METH_O, NULL},
    {"buf_fill_info", buf_fill_info, METH_VARARGS, NULL},
    {"buf_to_contiguous_bad", buf_to_contiguous_bad, METH_O, NULL},
    {"buf_fill_strides", buf_fill_strides, METH_O, NULL},
    {"mv_from_object", mv_from_object, METH_O, NULL},
    {"mv_from_memory", mv_from_memory, METH_O, NULL},
    {"mv_raw", mv_raw, METH_NOARGS, NULL},
    {"mv_from_buffer", mv_from_buffer, METH_O, NULL},
    {"mv_contiguous", mv_contiguous, METH_VARARGS, NULL},
    {"cap_new", cap_new, METH_VARARGS, NULL},
    {"cap_get", cap_get, METH_VARARGS, NULL},
    {"cap_valid", cap_valid, METH_VARARGS, NULL},
    {"cap_fields", cap_fields, METH_O, NULL},
    {"cap_errors", cap_errors, METH_O, NULL},
    {"cap_import", cap_import, METH_O, NULL},
    {"cap_destructor_runs", cap_destructor_runs, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w12_text", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w12_text(void)
{
    PyObject *m = PyModule_Create(&module);
    if (m == NULL) {
        return NULL;
    }
    null_sentinel = PyList_New(0);
    if (PyModule_AddObjectRef(m, "NULL", null_sentinel) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    PyObject *cap = PyCapsule_New(&capsule_payload, "w12_text.api", NULL);
    if (PyModule_Add(m, "api", cap) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
