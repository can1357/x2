/* W5 callables: PyMemberDef access for every Py_T_* type (reads, writes, truncation warnings,
   read-only and delete errors), PyGetSetDef getters and setters with closures, and
   PyMember_GetOne/SetOne and PyDescr_NewMember/NewGetSet called directly. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    short f_short;
    int f_int;
    long f_long;
    float f_float;
    double f_double;
    const char *f_string;
    PyObject *f_object;
    char f_char;
    signed char f_byte;
    unsigned char f_ubyte;
    unsigned short f_ushort;
    unsigned int f_uint;
    unsigned long f_ulong;
    char f_inplace[8];
    char f_bool;
    PyObject *f_object_ex;
    long long f_longlong;
    unsigned long long f_ulonglong;
    Py_ssize_t f_ssize;
    int f_readonly;
    int stored;
} RecObject;

#define OFF(field) offsetof(RecObject, field)

static PyMemberDef rec_members[] = {
    {"short", Py_T_SHORT, OFF(f_short), 0, "a short"},
    {"int", Py_T_INT, OFF(f_int), 0, NULL},
    {"long", Py_T_LONG, OFF(f_long), 0, NULL},
    {"float", Py_T_FLOAT, OFF(f_float), 0, NULL},
    {"double", Py_T_DOUBLE, OFF(f_double), 0, NULL},
    {"string", Py_T_STRING, OFF(f_string), 0, NULL},
    {"object", _Py_T_OBJECT, OFF(f_object), 0, NULL},
    {"char", Py_T_CHAR, OFF(f_char), 0, NULL},
    {"byte", Py_T_BYTE, OFF(f_byte), 0, NULL},
    {"ubyte", Py_T_UBYTE, OFF(f_ubyte), 0, NULL},
    {"ushort", Py_T_USHORT, OFF(f_ushort), 0, NULL},
    {"uint", Py_T_UINT, OFF(f_uint), 0, NULL},
    {"ulong", Py_T_ULONG, OFF(f_ulong), 0, NULL},
    {"inplace", Py_T_STRING_INPLACE, OFF(f_inplace), 0, NULL},
    {"bool", Py_T_BOOL, OFF(f_bool), 0, NULL},
    {"object_ex", Py_T_OBJECT_EX, OFF(f_object_ex), 0, NULL},
    {"longlong", Py_T_LONGLONG, OFF(f_longlong), 0, NULL},
    {"ulonglong", Py_T_ULONGLONG, OFF(f_ulonglong), 0, NULL},
    {"ssize", Py_T_PYSSIZET, OFF(f_ssize), 0, NULL},
    {"readonly", Py_T_INT, OFF(f_readonly), Py_READONLY, "read only"},
    {"none", _Py_T_NONE, 0, Py_READONLY, NULL},
    {NULL, 0, 0, 0, NULL},
};

static PyObject *
get_value(PyObject *self, void *closure)
{
    return Py_BuildValue("(is)", ((RecObject *)self)->stored, (const char *)closure);
}

static int
set_value(PyObject *self, PyObject *value, void *closure)
{
    if (value == NULL) {
        PyErr_Format(PyExc_TypeError, "cannot delete %s", (const char *)closure);
        return -1;
    }
    int stored = (int)PyLong_AsLong(value);
    if (stored == -1 && PyErr_Occurred()) {
        return -1;
    }
    ((RecObject *)self)->stored = stored;
    return 0;
}

static PyObject *
get_null(PyObject *self, void *closure)
{
    return NULL;
}

static int
set_fail_silently(PyObject *self, PyObject *value, void *closure)
{
    return -1;
}

static PyGetSetDef rec_getsets[] = {
    {"value", get_value, set_value, "the stored value", "closure-a"},
    {"getonly", get_value, NULL, NULL, "closure-b"},
    {"setonly", NULL, set_value, NULL, "closure-c"},
    {"null", get_null, set_fail_silently, NULL, NULL},
    {NULL, NULL, NULL, NULL, NULL},
};

static void
rec_dealloc(PyObject *self)
{
    RecObject *rec = (RecObject *)self;
    Py_XDECREF(rec->f_object);
    Py_XDECREF(rec->f_object_ex);
    Py_TYPE(self)->tp_free(self);
}

static PyObject *
rec_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    RecObject *rec = (RecObject *)type->tp_alloc(type, 0);
    if (rec == NULL) {
        return NULL;
    }
    rec->f_string = "text";
    rec->f_char = 'c';
    memcpy(rec->f_inplace, "inline", 7);
    rec->f_readonly = 42;
    rec->f_ulonglong = 18446744073709551615ULL;
    return (PyObject *)rec;
}

static PyTypeObject Rec_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "callables_members.Rec",
    .tp_basicsize = sizeof(RecObject),
    .tp_dealloc = rec_dealloc,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_members = rec_members,
    .tp_getset = rec_getsets,
    .tp_new = rec_new,
};

static PyMemberDef relative_member = {"rel", Py_T_INT, 0, Py_RELATIVE_OFFSET, NULL};
static PyMemberDef bad_type_member = {"bad", 99, OFF(f_int), 0, NULL};

static PyObject *
c_get_one(PyObject *self, PyObject *args)
{
    PyObject *obj;
    int index;
    if (!PyArg_ParseTuple(args, "Oi", &obj, &index)) {
        return NULL;
    }
    PyMemberDef *def = index < 0 ? (index == -1 ? &relative_member : &bad_type_member)
                                 : &rec_members[index];
    return PyMember_GetOne((const char *)obj, def);
}

static PyObject *
c_set_one(PyObject *self, PyObject *args)
{
    PyObject *obj, *value;
    int index;
    if (!PyArg_ParseTuple(args, "OiO", &obj, &index, &value)) {
        return NULL;
    }
    PyMemberDef *def = index < 0 ? (index == -1 ? &relative_member : &bad_type_member)
                                 : &rec_members[index];
    if (PyMember_SetOne((char *)obj, def, value) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
c_new_member_relative(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyDescr_NewMember(&Rec_Type, &relative_member);
}

static PyObject *
c_new_descriptors(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *member = PyDescr_NewMember(&Rec_Type, &rec_members[1]);
    if (member == NULL) {
        return NULL;
    }
    PyObject *getset = PyDescr_NewGetSet(&Rec_Type, &rec_getsets[0]);
    if (getset == NULL) {
        Py_DECREF(member);
        return NULL;
    }
    return Py_BuildValue("(NNii)", member, getset, PyDescr_IsData(member),
                         PyDescr_IsData(getset));
}

static PyMethodDef members_functions[] = {
    {"get_one", c_get_one, METH_VARARGS, NULL},
    {"set_one", c_set_one, METH_VARARGS, NULL},
    {"new_member_relative", c_new_member_relative, METH_NOARGS, NULL},
    {"new_descriptors", c_new_descriptors, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef members_module = {
    PyModuleDef_HEAD_INIT, "callables_members", NULL, -1, members_functions,
};

PyMODINIT_FUNC
PyInit_callables_members(void)
{
    if (PyType_Ready(&Rec_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&members_module);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Rec", (PyObject *)&Rec_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
