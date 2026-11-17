/* The buffer protocol both ways: a C exporter (bf_getbuffer/bf_releasebuffer with format,
   shape, strides, readonly and export counting) consumed by memoryview, bytes and struct, and
   a C consumer (PyObject_GetBuffer with PyBUF_* requests) over bytes, bytearray, memoryview
   slices, array.array and the exporter; PyBuffer_* helpers. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

typedef struct {
    PyObject_HEAD
    int data[6];
    Py_ssize_t shape[2];
    Py_ssize_t strides[2];
    int exports;
    int readonly;
} GridObject;

static PyObject *
grid_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    int readonly = 0;
    if (!PyArg_ParseTuple(args, "|p:Grid", &readonly)) {
        return NULL;
    }
    GridObject *self = (GridObject *)type->tp_alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    for (int i = 0; i < 6; i++) {
        self->data[i] = i * 10;
    }
    self->shape[0] = 2;
    self->shape[1] = 3;
    self->strides[0] = 3 * sizeof(int);
    self->strides[1] = sizeof(int);
    self->exports = 0;
    self->readonly = readonly;
    return (PyObject *)self;
}

static int
grid_getbuffer(PyObject *op, Py_buffer *view, int flags)
{
    GridObject *self = (GridObject *)op;
    if ((flags & PyBUF_WRITABLE) && self->readonly) {
        PyErr_SetString(PyExc_BufferError, "Grid is read-only");
        return -1;
    }
    if ((flags & PyBUF_ND) != PyBUF_ND) {
        PyErr_SetString(PyExc_BufferError, "Grid needs a shape-aware consumer");
        return -1;
    }
    view->obj = Py_NewRef(op);
    view->buf = self->data;
    view->len = sizeof(self->data);
    view->readonly = self->readonly;
    view->itemsize = sizeof(int);
    view->format = (flags & PyBUF_FORMAT) ? "i" : NULL;
    view->ndim = 2;
    view->shape = self->shape;
    view->strides = (flags & PyBUF_STRIDES) == PyBUF_STRIDES ? self->strides : NULL;
    view->suboffsets = NULL;
    view->internal = NULL;
    self->exports++;
    return 0;
}

static void
grid_releasebuffer(PyObject *op, Py_buffer *view)
{
    ((GridObject *)op)->exports--;
}

static PyObject *
grid_exports(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((GridObject *)op)->exports);
}

static PyMethodDef grid_methods[] = {
    {"exports", grid_exports, METH_NOARGS, NULL},
    {NULL}
};

static PyBufferProcs grid_as_buffer = {grid_getbuffer, grid_releasebuffer};

static PyTypeObject Grid_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_buffer.Grid",
    .tp_basicsize = sizeof(GridObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_new = grid_new,
    .tp_as_buffer = &grid_as_buffer,
    .tp_methods = grid_methods,
};

static PyObject *
describe(PyObject *module, PyObject *args)
{
    PyObject *obj;
    int flags;
    if (!PyArg_ParseTuple(args, "Oi", &obj, &flags)) {
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(obj, &view, flags) < 0) {
        return NULL;
    }
    PyObject *shape = PyList_New(0);
    PyObject *strides = PyList_New(0);
    for (int i = 0; shape && strides && i < view.ndim; i++) {
        PyObject *s = PyLong_FromSsize_t(view.shape ? view.shape[i] : -1);
        PyObject *t = PyLong_FromSsize_t(view.strides ? view.strides[i] : -1);
        if (!s || !t || PyList_Append(shape, s) < 0 || PyList_Append(strides, t) < 0) {
            Py_XDECREF(s);
            Py_XDECREF(t);
            Py_CLEAR(shape);
            break;
        }
        Py_DECREF(s);
        Py_DECREF(t);
    }
    PyObject *result = NULL;
    if (shape != NULL && strides != NULL) {
        char *copy = PyMem_Malloc(view.len ? view.len : 1);
        if (copy == NULL) {
            PyErr_NoMemory();
        }
        else if (PyBuffer_ToContiguous(copy, &view, view.len, 'C') == 0) {
            result = Py_BuildValue("(nnizsiNNiiy#)", view.len, view.itemsize, view.readonly,
                                   view.format, "|", view.ndim, shape, strides,
                                   PyBuffer_IsContiguous(&view, 'C'),
                                   PyBuffer_IsContiguous(&view, 'F'), copy, view.len);
            shape = strides = NULL;
        }
        PyMem_Free(copy);
    }
    Py_XDECREF(shape);
    Py_XDECREF(strides);
    PyBuffer_Release(&view);
    return result;
}

static PyObject *
fill(PyObject *module, PyObject *args)
{
    PyObject *obj;
    int byte;
    if (!PyArg_ParseTuple(args, "Oi", &obj, &byte)) {
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(obj, &view, PyBUF_WRITABLE | PyBUF_C_CONTIGUOUS) < 0) {
        return NULL;
    }
    memset(view.buf, byte, view.len);
    Py_ssize_t len = view.len;
    PyBuffer_Release(&view);
    return PyLong_FromSsize_t(len);
}

static PyObject *
check_buffer(PyObject *module, PyObject *obj)
{
    return PyBool_FromLong(PyObject_CheckBuffer(obj));
}

static PyObject *
from_memory(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    static char storage[8] = "abcdefg";
    PyObject *view = PyMemoryView_FromMemory(storage, 7, PyBUF_READ);
    return view;
}

static PyMethodDef methods[] = {
    {"describe", describe, METH_VARARGS, NULL},
    {"fill", fill, METH_VARARGS, NULL},
    {"check_buffer", check_buffer, METH_O, NULL},
    {"from_memory", from_memory, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_buffer", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_buffer(void)
{
    if (PyType_Ready(&Grid_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Grid", (PyObject *)&Grid_Type) < 0 ||
        PyModule_AddIntConstant(module, "SIMPLE", PyBUF_SIMPLE) < 0 ||
        PyModule_AddIntConstant(module, "FULL_RO", PyBUF_FULL_RO) < 0 ||
        PyModule_AddIntConstant(module, "RECORDS_RO", PyBUF_RECORDS_RO) < 0 ||
        PyModule_AddIntConstant(module, "ND", PyBUF_ND) < 0 ||
        PyModule_AddIntConstant(module, "WRITABLE", PyBUF_WRITABLE) < 0 ||
        PyModule_AddIntConstant(module, "C_CONTIGUOUS", PyBUF_C_CONTIGUOUS) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
