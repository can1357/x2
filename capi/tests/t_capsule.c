/* Capsules: creation, name checks, pointer/context/name/destructor accessors, the destructor
   run at release, and PyCapsule_Import of a capsule exported as a module attribute. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    int (*twice)(int);
    const char *label;
} api_table;

static int
twice(int x)
{
    return 2 * x;
}

static api_table API = {twice, "t_capsule api v1"};

static int destructor_calls = 0;
static char context_marker = 'c';

static void
counting_destructor(PyObject *capsule)
{
    destructor_calls++;
}

static PyObject *
make(PyObject *module, PyObject *args)
{
    const char *name = NULL;
    int with_destructor = 0;
    if (!PyArg_ParseTuple(args, "zp", &name, &with_destructor)) {
        return NULL;
    }
    char *stored = NULL;
    if (name != NULL) {
        size_t length = strlen(name) + 1;
        stored = PyMem_Malloc(length);
        if (stored == NULL) {
            return PyErr_NoMemory();
        }
        memcpy(stored, name, length);
    }
    /* The name must outlive the capsule; this test leaks it on purpose (tiny). */
    return PyCapsule_New(&API, stored, with_destructor ? counting_destructor : NULL);
}

static PyObject *
inspect(PyObject *module, PyObject *args)
{
    PyObject *capsule;
    const char *name = NULL;
    if (!PyArg_ParseTuple(args, "Oz", &capsule, &name)) {
        return NULL;
    }
    api_table *table = PyCapsule_GetPointer(capsule, name);
    if (table == NULL) {
        return NULL;
    }
    const char *stored = PyCapsule_GetName(capsule);
    return Py_BuildValue("(sizi)", table->label, table->twice(21), stored,
                         PyCapsule_IsValid(capsule, name));
}

static PyObject *
mutate(PyObject *module, PyObject *capsule)
{
    if (PyCapsule_SetContext(capsule, &context_marker) < 0) {
        return NULL;
    }
    void *context = PyCapsule_GetContext(capsule);
    if (PyCapsule_SetPointer(capsule, NULL) == 0) {
        PyErr_SetString(PyExc_AssertionError, "SetPointer(NULL) succeeded");
        return NULL;
    }
    PyErr_Clear();
    if (PyCapsule_SetDestructor(capsule, counting_destructor) < 0) {
        return NULL;
    }
    return PyBool_FromLong(context == &context_marker);
}

static PyObject *
calls(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(destructor_calls);
}

static PyObject *
import(PyObject *module, PyObject *arg)
{
    const char *name = PyUnicode_AsUTF8(arg);
    if (name == NULL) {
        return NULL;
    }
    api_table *table = PyCapsule_Import(name, 0);
    if (table == NULL) {
        return NULL;
    }
    return Py_BuildValue("(si)", table->label, table->twice(5));
}

static PyMethodDef methods[] = {
    {"make", make, METH_VARARGS, NULL},
    {"inspect", inspect, METH_VARARGS, NULL},
    {"mutate", mutate, METH_O, NULL},
    {"calls", calls, METH_NOARGS, NULL},
    {"import_", import, METH_O, NULL},
    {NULL}
};

static int
module_exec(PyObject *module)
{
    PyObject *capsule = PyCapsule_New(&API, "t_capsule._C_API", NULL);
    if (capsule == NULL) {
        return -1;
    }
    return PyModule_Add(module, "_C_API", capsule);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, module_exec},
    {0, NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_capsule",
    .m_size = 0,
    .m_methods = methods,
    .m_slots = slots,
};

PyMODINIT_FUNC
PyInit_t_capsule(void)
{
    return PyModuleDef_Init(&module_def);
}
