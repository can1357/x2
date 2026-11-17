/* A static type (PyTypeObject in C) with number, sequence, mapping, richcompare, hash,
   repr/str, iter/iternext, call and getattro slots, members and getsets. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    long x;
    long y;
    double weight;
    PyObject *label;
    PyObject *extra;
} VecObject;

static PyTypeObject Vec_Type;
static PyTypeObject VecIter_Type;

#define Vec_Check(op) PyObject_TypeCheck(op, &Vec_Type)

static PyObject *
vec_make(PyTypeObject *type, long x, long y)
{
    VecObject *self = (VecObject *)type->tp_alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    self->x = x;
    self->y = y;
    self->weight = 1.0;
    self->label = Py_NewRef(Py_None);
    self->extra = NULL;
    return (PyObject *)self;
}

static PyObject *
vec_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"x", "y", NULL};
    long x = 0, y = 0;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|ll:Vec", kwlist, &x, &y)) {
        return NULL;
    }
    return vec_make(type, x, y);
}

static int
vec_init(PyObject *op, PyObject *args, PyObject *kwargs)
{
    return 0;
}

static void
vec_dealloc(PyObject *op)
{
    VecObject *self = (VecObject *)op;
    Py_XDECREF(self->label);
    Py_XDECREF(self->extra);
    Py_TYPE(op)->tp_free(op);
}

static PyObject *
vec_repr(PyObject *op)
{
    VecObject *self = (VecObject *)op;
    return PyUnicode_FromFormat("Vec(%ld, %ld)", self->x, self->y);
}

static PyObject *
vec_str(PyObject *op)
{
    VecObject *self = (VecObject *)op;
    return PyUnicode_FromFormat("<%ld|%ld>", self->x, self->y);
}

static Py_hash_t
vec_hash(PyObject *op)
{
    VecObject *self = (VecObject *)op;
    Py_hash_t h = (Py_hash_t)(self->x * 1000003L) ^ (Py_hash_t)self->y;
    return h == -1 ? -2 : h;
}

static PyObject *
vec_richcompare(PyObject *a, PyObject *b, int op)
{
    if (!Vec_Check(a) || !Vec_Check(b)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    VecObject *u = (VecObject *)a, *v = (VecObject *)b;
    long left = u->x * u->x + u->y * u->y, right = v->x * v->x + v->y * v->y;
    if (op == Py_EQ || op == Py_NE) {
        int equal = u->x == v->x && u->y == v->y;
        return PyBool_FromLong(op == Py_EQ ? equal : !equal);
    }
    Py_RETURN_RICHCOMPARE(left, right, op);
}

static PyObject *
vec_add(PyObject *a, PyObject *b)
{
    if (!Vec_Check(a) || !Vec_Check(b)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    VecObject *u = (VecObject *)a, *v = (VecObject *)b;
    return vec_make(Py_TYPE(a), u->x + v->x, u->y + v->y);
}

static PyObject *
vec_multiply(PyObject *a, PyObject *b)
{
    PyObject *vec = Vec_Check(a) ? a : b;
    PyObject *scalar = vec == a ? b : a;
    if (!Vec_Check(vec) || !PyLong_Check(scalar)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    long k = PyLong_AsLong(scalar);
    if (k == -1 && PyErr_Occurred()) {
        return NULL;
    }
    VecObject *v = (VecObject *)vec;
    return vec_make(Py_TYPE(vec), v->x * k, v->y * k);
}

static PyObject *
vec_negative(PyObject *op)
{
    VecObject *v = (VecObject *)op;
    return vec_make(Py_TYPE(op), -v->x, -v->y);
}

static PyObject *
vec_absolute(PyObject *op)
{
    VecObject *v = (VecObject *)op;
    return PyLong_FromLong(labs(v->x) + labs(v->y));
}

static int
vec_bool(PyObject *op)
{
    VecObject *v = (VecObject *)op;
    return v->x != 0 || v->y != 0;
}

static PyObject *
vec_index(PyObject *op)
{
    VecObject *v = (VecObject *)op;
    return PyLong_FromLong(v->x * 10 + v->y);
}

static PyObject *
vec_inplace_add(PyObject *a, PyObject *b)
{
    if (!Vec_Check(b)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    VecObject *u = (VecObject *)a, *v = (VecObject *)b;
    u->x += v->x;
    u->y += v->y;
    return Py_NewRef(a);
}

static PyNumberMethods vec_as_number = {
    .nb_add = vec_add,
    .nb_multiply = vec_multiply,
    .nb_negative = vec_negative,
    .nb_absolute = vec_absolute,
    .nb_bool = vec_bool,
    .nb_index = vec_index,
    .nb_inplace_add = vec_inplace_add,
};

static Py_ssize_t
vec_length(PyObject *op)
{
    return 2;
}

static PyObject *
vec_item(PyObject *op, Py_ssize_t i)
{
    VecObject *v = (VecObject *)op;
    if (i == 0) {
        return PyLong_FromLong(v->x);
    }
    if (i == 1) {
        return PyLong_FromLong(v->y);
    }
    PyErr_SetString(PyExc_IndexError, "Vec index out of range");
    return NULL;
}

static int
vec_contains(PyObject *op, PyObject *value)
{
    VecObject *v = (VecObject *)op;
    long n = PyLong_AsLong(value);
    if (n == -1 && PyErr_Occurred()) {
        PyErr_Clear();
        return 0;
    }
    return n == v->x || n == v->y;
}

static PySequenceMethods vec_as_sequence = {
    .sq_length = vec_length,
    .sq_item = vec_item,
    .sq_contains = vec_contains,
};

static PyObject *
vec_subscript(PyObject *op, PyObject *key)
{
    if (PyUnicode_Check(key)) {
        if (PyUnicode_CompareWithASCIIString(key, "x") == 0) {
            return PyLong_FromLong(((VecObject *)op)->x);
        }
        if (PyUnicode_CompareWithASCIIString(key, "y") == 0) {
            return PyLong_FromLong(((VecObject *)op)->y);
        }
        PyErr_SetObject(PyExc_KeyError, key);
        return NULL;
    }
    Py_ssize_t i = PyNumber_AsSsize_t(key, PyExc_IndexError);
    if (i == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (i < 0) {
        i += 2;
    }
    return vec_item(op, i);
}

static int
vec_ass_subscript(PyObject *op, PyObject *key, PyObject *value)
{
    VecObject *v = (VecObject *)op;
    if (value == NULL) {
        PyErr_SetString(PyExc_TypeError, "Vec components cannot be deleted");
        return -1;
    }
    Py_ssize_t i = PyNumber_AsSsize_t(key, PyExc_IndexError);
    if (i == -1 && PyErr_Occurred()) {
        return -1;
    }
    long n = PyLong_AsLong(value);
    if (n == -1 && PyErr_Occurred()) {
        return -1;
    }
    if (i == 0) {
        v->x = n;
    }
    else if (i == 1) {
        v->y = n;
    }
    else {
        PyErr_SetString(PyExc_IndexError, "Vec assignment index out of range");
        return -1;
    }
    return 0;
}

static PyMappingMethods vec_as_mapping = {
    .mp_length = vec_length,
    .mp_subscript = vec_subscript,
    .mp_ass_subscript = vec_ass_subscript,
};

static PyObject *
vec_call(PyObject *op, PyObject *args, PyObject *kwargs)
{
    VecObject *v = (VecObject *)op;
    long k = 1;
    if (!PyArg_ParseTuple(args, "|l:Vec.__call__", &k)) {
        return NULL;
    }
    if (kwargs != NULL && PyDict_GET_SIZE(kwargs) != 0) {
        PyErr_SetString(PyExc_TypeError, "Vec() call takes no keyword arguments");
        return NULL;
    }
    return Py_BuildValue("(ll)", v->x * k, v->y * k);
}

static PyObject *
vec_getattro(PyObject *op, PyObject *name)
{
    if (PyUnicode_Check(name) && PyUnicode_CompareWithASCIIString(name, "magic") == 0) {
        return PyUnicode_FromString("from tp_getattro");
    }
    return PyObject_GenericGetAttr(op, name);
}

static PyObject *
vec_get_norm2(PyObject *op, void *closure)
{
    VecObject *v = (VecObject *)op;
    return PyLong_FromLong(v->x * v->x + v->y * v->y);
}

static PyObject *
vec_get_component(PyObject *op, void *closure)
{
    VecObject *v = (VecObject *)op;
    return PyLong_FromLong(closure == NULL ? v->x : v->y);
}

static int
vec_set_component(PyObject *op, PyObject *value, void *closure)
{
    VecObject *v = (VecObject *)op;
    if (value == NULL) {
        PyErr_SetString(PyExc_AttributeError, "cannot delete a component");
        return -1;
    }
    long n = PyLong_AsLong(value);
    if (n == -1 && PyErr_Occurred()) {
        return -1;
    }
    if (closure == NULL) {
        v->x = n;
    }
    else {
        v->y = n;
    }
    return 0;
}

static PyGetSetDef vec_getset[] = {
    {"norm2", vec_get_norm2, NULL, "squared length", NULL},
    {"x", vec_get_component, vec_set_component, "x component", NULL},
    {"y", vec_get_component, vec_set_component, "y component", (void *)1},
    {NULL}
};

static PyMemberDef vec_members[] = {
    {"weight", Py_T_DOUBLE, offsetof(VecObject, weight), 0, "weight"},
    {"label", Py_T_OBJECT_EX, offsetof(VecObject, label), 0, "label"},
    {"extra", Py_T_OBJECT_EX, offsetof(VecObject, extra), 0, "extra"},
    {"raw_x", Py_T_LONG, offsetof(VecObject, x), Py_READONLY, "x as a read-only member"},
    {NULL}
};

static PyObject *
vec_dot(PyObject *op, PyObject *other)
{
    if (!Vec_Check(other)) {
        PyErr_Format(PyExc_TypeError, "dot() argument must be Vec, not %.200s",
                     Py_TYPE(other)->tp_name);
        return NULL;
    }
    VecObject *u = (VecObject *)op, *v = (VecObject *)other;
    return PyLong_FromLong(u->x * v->x + u->y * v->y);
}

static PyMethodDef vec_methods[] = {
    {"dot", vec_dot, METH_O, "dot product"},
    {NULL}
};

/* ---- iterator ---- */

typedef struct {
    PyObject_HEAD
    PyObject *vec;
    int index;
} VecIterObject;

static PyObject *
vec_iter(PyObject *op)
{
    VecIterObject *it = PyObject_New(VecIterObject, &VecIter_Type);
    if (it == NULL) {
        return NULL;
    }
    it->vec = Py_NewRef(op);
    it->index = 0;
    return (PyObject *)it;
}

static void
veciter_dealloc(PyObject *op)
{
    Py_DECREF(((VecIterObject *)op)->vec);
    PyObject_Free(op);
}

static PyObject *
veciter_next(PyObject *op)
{
    VecIterObject *it = (VecIterObject *)op;
    if (it->index >= 2) {
        return NULL;
    }
    return vec_item(it->vec, it->index++);
}

static PyTypeObject VecIter_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_statictype.VecIterator",
    .tp_basicsize = sizeof(VecIterObject),
    .tp_dealloc = veciter_dealloc,
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_iter = PyObject_SelfIter,
    .tp_iternext = veciter_next,
};

static PyTypeObject Vec_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_statictype.Vec",
    .tp_basicsize = sizeof(VecObject),
    .tp_dealloc = vec_dealloc,
    .tp_repr = vec_repr,
    .tp_as_number = &vec_as_number,
    .tp_as_sequence = &vec_as_sequence,
    .tp_as_mapping = &vec_as_mapping,
    .tp_hash = vec_hash,
    .tp_call = vec_call,
    .tp_str = vec_str,
    .tp_getattro = vec_getattro,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_doc = PyDoc_STR("Vec(x=0, y=0)\n--\n\nAn integer 2-vector."),
    .tp_richcompare = vec_richcompare,
    .tp_iter = vec_iter,
    .tp_methods = vec_methods,
    .tp_members = vec_members,
    .tp_getset = vec_getset,
    .tp_init = vec_init,
    .tp_new = vec_new,
};

static PyObject *
call_slots(PyObject *self, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    PyObject *sum = PyNumber_Add(a, b);
    PyObject *neg = sum ? PyNumber_Negative(sum) : NULL;
    PyObject *item = neg ? PySequence_GetItem(neg, 1) : NULL;
    PyObject *hashable = item ? PyLong_FromSsize_t(PyObject_Hash(a) == PyObject_Hash(b)) : NULL;
    int less = hashable ? PyObject_RichCompareBool(a, b, Py_LT) : -1;
    PyObject *result = NULL;
    if (less >= 0) {
        result = Py_BuildValue("(OOOOi)", sum, neg, item, hashable, less);
    }
    Py_XDECREF(sum);
    Py_XDECREF(neg);
    Py_XDECREF(item);
    Py_XDECREF(hashable);
    return result;
}

static PyMethodDef module_methods[] = {
    {"call_slots", call_slots, METH_VARARGS, "call slots of a and b through the abstract API"},
    {NULL}
};

static int
module_exec(PyObject *module)
{
    if (PyType_Ready(&VecIter_Type) < 0 || PyType_Ready(&Vec_Type) < 0) {
        return -1;
    }
    return PyModule_AddType(module, &Vec_Type);
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, module_exec},
    {0, NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_statictype",
    .m_size = 0,
    .m_methods = module_methods,
    .m_slots = module_slots,
};

PyMODINIT_FUNC
PyInit_t_statictype(void)
{
    return PyModuleDef_Init(&module_def);
}
