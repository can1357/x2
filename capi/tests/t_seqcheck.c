/* MapOnly: see below.  Seq: a static C type with sq_length/sq_item, mp_subscript and tp_iter = PySeqIter_New (numpy's
   ndarray: array_iter, array_item, array_subscript): instances of a Python subclass must still pass PySequence_Check, so
   PySeqIter_New accepts them. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static Py_ssize_t
seq_length(PyObject *self)
{
    return 3;
}

static PyObject *
seq_item(PyObject *self, Py_ssize_t i)
{
    if (i < 0 || i >= 3) {
        PyErr_SetString(PyExc_IndexError, "Seq index out of range");
        return NULL;
    }
    return PyLong_FromSsize_t(i * 10);
}

static PyObject *
seq_subscript(PyObject *self, PyObject *key)
{
    Py_ssize_t i = PyNumber_AsSsize_t(key, PyExc_IndexError);
    if (i == -1 && PyErr_Occurred()) {
        return NULL;
    }
    return seq_item(self, i);
}

static PyMappingMethods seq_as_mapping = {
    .mp_length = seq_length,
    .mp_subscript = seq_subscript,
};

static PyObject *
seq_iter(PyObject *self)
{
    return PySeqIter_New(self);
}

static PySequenceMethods seq_as_sequence = {
    .sq_length = seq_length,
    .sq_item = seq_item,
};

static PyTypeObject Seq_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_seqcheck.Seq",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_sequence = &seq_as_sequence,
    .tp_as_mapping = &seq_as_mapping,
    .tp_iter = seq_iter,
    .tp_new = PyType_GenericNew,
};

/* numpy's scalar types: mp_subscript only (gentype_as_mapping), no sq_item, no tp_iter: CPython
   does not treat the instances as sequences, so iter() raises TypeError. */
static PyTypeObject MapOnly_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_seqcheck.MapOnly",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_mapping = &seq_as_mapping,
    .tp_new = PyType_GenericNew,
};

static PyObject *
check(PyObject *module, PyObject *obj)
{
    PyTypeObject *tp = Py_TYPE(obj);
    return Py_BuildValue("(iii)", PySequence_Check(obj),
                         tp->tp_as_sequence != NULL && tp->tp_as_sequence->sq_item != NULL,
                         tp->tp_iter != NULL);
}

static PyMethodDef methods[] = {
    {"check", check, METH_O, "PySequence_Check and the slots C sees"},
    {NULL},
};

/* Cython's memoryview: sq_item and mp_subscript, no tp_iter; `_memoryviewslice` is a static
   subclass without suites of its own, which inherits the base's sequence suite. */
static PyTypeObject SeqNoIter_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_seqcheck.SeqNoIter",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_sequence = &seq_as_sequence,
    .tp_as_mapping = &seq_as_mapping,
    .tp_new = PyType_GenericNew,
};

static PyTypeObject SeqNoIterSub_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_seqcheck.SeqNoIterSub",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

/* numpy's void: a subclass of a mapping-only type (generic) with a sequence suite of its own. */
static PyTypeObject MapSeq_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_seqcheck.MapSeq",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_sequence = &seq_as_sequence,
};

/* The same pair made from specs (Cython with type specs): heap types. */
static PyType_Slot spec_seq_slots[] = {
    {Py_sq_length, seq_length},
    {Py_sq_item, seq_item},
    {Py_mp_length, seq_length},
    {Py_mp_subscript, seq_subscript},
    {0, NULL},
};

static PyType_Spec spec_seq = {
    "t_seqcheck.SpecSeq", sizeof(PyObject), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    spec_seq_slots,
};

static PyType_Slot spec_sub_slots[] = {
    {0, NULL},
};

static PyType_Spec spec_sub = {
    "t_seqcheck.SpecSeqSub", sizeof(PyObject), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    spec_sub_slots,
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_seqcheck", NULL, 0, methods, NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_seqcheck(void)
{
    SeqNoIterSub_Type.tp_base = &SeqNoIter_Type;
    MapSeq_Type.tp_base = &MapOnly_Type;
    if (PyType_Ready(&Seq_Type) < 0 || PyType_Ready(&MapOnly_Type) < 0 ||
        PyType_Ready(&SeqNoIter_Type) < 0 || PyType_Ready(&SeqNoIterSub_Type) < 0 ||
        PyType_Ready(&MapSeq_Type) < 0) {
        return NULL;
    }
    PyObject *m = PyModule_Create(&module);
    if (m != NULL && (PyModule_AddObjectRef(m, "Seq", (PyObject *)&Seq_Type) < 0 ||
                      PyModule_AddObjectRef(m, "MapOnly", (PyObject *)&MapOnly_Type) < 0 ||
                      PyModule_AddObjectRef(m, "SeqNoIter", (PyObject *)&SeqNoIter_Type) < 0 ||
                      PyModule_AddObjectRef(m, "SeqNoIterSub", (PyObject *)&SeqNoIterSub_Type) < 0 ||
                      PyModule_AddObjectRef(m, "MapSeq", (PyObject *)&MapSeq_Type) < 0)) {
        Py_CLEAR(m);
    }
    if (m == NULL) {
        return NULL;
    }
    PyObject *spec_base = PyType_FromSpec(&spec_seq);
    PyObject *spec_child = spec_base == NULL ? NULL : PyType_FromSpecWithBases(&spec_sub, spec_base);
    if (spec_child == NULL || PyModule_AddObjectRef(m, "SpecSeq", spec_base) < 0 ||
        PyModule_AddObjectRef(m, "SpecSeqSub", spec_child) < 0) {
        Py_XDECREF(spec_base);
        Py_XDECREF(spec_child);
        Py_DECREF(m);
        return NULL;
    }
    Py_DECREF(spec_base);
    Py_DECREF(spec_child);
    return m;
}
