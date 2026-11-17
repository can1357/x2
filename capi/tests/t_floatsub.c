/* C-primary float and complex subtype instances (numpy float64/complex128 style): tp_alloc,
   ob_fval/cval written by C, then used from Python: arithmetic, float(), hashing, formatting,
   json, math, extra C fields, and PyFloat_AS_DOUBLE/PyComplexObject.cval reads. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
typedef struct { PyFloatObject base; double extra; } FS;
typedef struct { PyComplexObject base; } CS;
static PyTypeObject FS_Type, CS_Type;
static PyObject *make(PyObject *m, PyObject *arg) {
    double v = PyFloat_AsDouble(arg);
    if (v == -1.0 && PyErr_Occurred()) return NULL;
    PyObject *o = FS_Type.tp_alloc(&FS_Type, 0);
    if (!o) return NULL;
    ((PyFloatObject *)o)->ob_fval = v;
    ((FS *)o)->extra = v * 2;
    return o;
}
static PyObject *makec(PyObject *m, PyObject *arg) {
    Py_complex c = PyComplex_AsCComplex(arg);
    if (c.real == -1.0 && PyErr_Occurred()) return NULL;
    PyObject *o = CS_Type.tp_alloc(&CS_Type, 0);
    if (!o) return NULL;
    ((PyComplexObject *)o)->cval = c;
    return o;
}
static PyObject *extra(PyObject *self, PyObject *unused) { return PyFloat_FromDouble(((FS *)self)->extra); }
static PyObject *peek(PyObject *m, PyObject *o) {
    if (PyComplex_Check(o)) { Py_complex c = ((PyComplexObject *)o)->cval; return Py_BuildValue("(dd)", c.real, c.imag); }
    return Py_BuildValue("(dd)", PyFloat_AS_DOUBLE(o), PyFloat_AsDouble(o));
}
static PyMethodDef fs_methods[] = {{"extra", extra, METH_NOARGS, NULL}, {NULL}};
static PyMethodDef methods[] = {{"make", make, METH_O, NULL}, {"makec", makec, METH_O, NULL}, {"peek", peek, METH_O, NULL}, {NULL}};
static struct PyModuleDef mod = {PyModuleDef_HEAD_INIT, "t_floatsub", NULL, -1, methods};
PyMODINIT_FUNC PyInit_t_floatsub(void) {
    FS_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    FS_Type.tp_name = "t_floatsub.FS"; FS_Type.tp_basicsize = sizeof(FS);
    FS_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE; FS_Type.tp_base = &PyFloat_Type; FS_Type.tp_methods = fs_methods;
    CS_Type = (PyTypeObject){PyVarObject_HEAD_INIT(NULL, 0)};
    CS_Type.tp_name = "t_floatsub.CS"; CS_Type.tp_basicsize = sizeof(CS);
    CS_Type.tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE; CS_Type.tp_base = &PyComplex_Type;
    if (PyType_Ready(&FS_Type) < 0 || PyType_Ready(&CS_Type) < 0) return NULL;
    PyObject *m = PyModule_Create(&mod);
    PyModule_AddObjectRef(m, "FS", (PyObject *)&FS_Type);
    PyModule_AddObjectRef(m, "CS", (PyObject *)&CS_Type);
    return m;
}
