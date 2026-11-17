/* W6: module objects, module definitions and slots, module state, the import API and the
   sys API, including their error paths. Each function returns a value or raises; the run
   script prints both. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

/* ---- helpers ---- */

static PyObject *
null_or_none(PyObject *result)
{
    if (result == NULL && !PyErr_Occurred()) {
        Py_RETURN_NONE;
    }
    return result;
}

static PyObject *
borrowed(PyObject *result)
{
    if (result == NULL) {
        if (PyErr_Occurred()) {
            return NULL;
        }
        return PyUnicode_FromString("<NULL>");
    }
    return Py_NewRef(result);
}

static PyObject *
status(int value)
{
    if (value < 0 && PyErr_Occurred()) {
        return NULL;
    }
    return PyLong_FromLong(value);
}

/* ---- module object accessors ---- */

static PyObject *
get_dict(PyObject *self, PyObject *arg)
{
    (void)self;
    return borrowed(PyModule_GetDict(arg));
}

static PyObject *
get_name(PyObject *self, PyObject *arg)
{
    (void)self;
    const char *name = PyModule_GetName(arg);
    if (name == NULL) {
        return NULL;
    }
    return PyUnicode_FromString(name);
}

static PyObject *
get_name_object(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyModule_GetNameObject(arg);
}

static PyObject *
get_filename_object(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyModule_GetFilenameObject(arg);
}

static PyObject *
get_def_is_null(PyObject *self, PyObject *arg)
{
    (void)self;
    PyModuleDef *def = PyModule_GetDef(arg);
    if (def == NULL && PyErr_Occurred()) {
        return NULL;
    }
    return PyBool_FromLong(def == NULL);
}

static PyObject *
get_state_is_null(PyObject *self, PyObject *arg)
{
    (void)self;
    void *state = PyModule_GetState(arg);
    if (state == NULL && PyErr_Occurred()) {
        return NULL;
    }
    return PyBool_FromLong(state == NULL);
}

static PyObject *
get_state_size(PyObject *self, PyObject *arg)
{
    (void)self;
    Py_ssize_t size = 99;
    if (PyModule_GetStateSize(arg, &size) < 0) {
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *result = Py_BuildValue("(nO)", size, exc);
        Py_DECREF(exc);
        return result;
    }
    return PyLong_FromSsize_t(size);
}

static PyObject *
get_token_is_null(PyObject *self, PyObject *arg)
{
    (void)self;
    void *token = (void *)1;
    if (PyModule_GetToken(arg, &token) < 0) {
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *result = Py_BuildValue("(OO)", token == NULL ? Py_True : Py_False, exc);
        Py_DECREF(exc);
        return result;
    }
    return PyBool_FromLong(token == NULL);
}

static PyObject *
new_module(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyModule_New(PyUnicode_AsUTF8(arg));
}

static PyObject *
new_module_object(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyModule_NewObject(arg);
}

static PyObject *
exec_module_api(PyObject *self, PyObject *arg)
{
    (void)self;
    return status(PyModule_Exec(arg));
}

/* ---- PyModule_Add* ---- */

static PyTypeObject Widget_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w6_module.Widget",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_new = PyType_GenericNew,
};

static PyObject *
noop(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return Py_NewRef(self);
}

static PyMethodDef bad_class_methods[] = {
    {"bad", noop, METH_NOARGS | METH_CLASS, NULL},
    {NULL}
};

static PyMethodDef extra_methods[] = {
    {"extra", noop, METH_NOARGS, "extra(): returns the module"},
    {NULL}
};

static PyObject *
add_things(PyObject *self, PyObject *target)
{
    (void)self;
    if (PyModule_AddIntConstant(target, "INT", -7) < 0
        || PyModule_AddStringConstant(target, "TEXT", "caf\xc3\xa9") < 0
        || PyModule_AddObjectRef(target, "REF", Py_None) < 0
        || PyModule_Add(target, "ADDED", PyLong_FromLong(3)) < 0
        || PyModule_AddType(target, &Widget_Type) < 0
        || PyModule_AddFunctions(target, extra_methods) < 0
        || PyModule_SetDocString(target, "new doc") < 0)
    {
        return NULL;
    }
    PyObject *value = PyLong_FromLong(11);
    if (PyModule_AddObject(target, "STOLEN", value) < 0) {
        Py_DECREF(value);
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
add_object_errors(PyObject *self, PyObject *target)
{
    (void)self;
    PyObject *results = PyList_New(0);
    if (results == NULL) {
        return NULL;
    }
    PyObject *module = PyModule_New("adderrors");
    if (module == NULL) {
        Py_DECREF(results);
        return NULL;
    }
    for (int i = 0; i < 5; i++) {
        int code;
        switch (i) {
            case 0: code = PyModule_AddObjectRef(target, "X", Py_None); break;
            case 1: code = PyModule_AddObjectRef(module, "X", NULL); break;
            case 2: code = PyModule_Add(module, "X", NULL); break;
            case 3: code = PyModule_AddFunctions(module, bad_class_methods); break;
            default: code = PyModule_AddIntConstant(target, "X", 1); break;
        }
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *item = Py_BuildValue("(iO)", code, exc ? exc : Py_None);
        Py_XDECREF(exc);
        if (item == NULL || PyList_Append(results, item) < 0) {
            Py_XDECREF(item);
            Py_DECREF(results);
            Py_DECREF(module);
            return NULL;
        }
        Py_DECREF(item);
    }
    Py_DECREF(module);
    return results;
}

/* ---- single-phase definitions ---- */

static PyModuleDef_Slot dummy_slots[] = {{0, NULL}};

static PyModuleDef create_with_slots_def = {
    PyModuleDef_HEAD_INIT, "w6_with_slots", NULL, 0, NULL, dummy_slots, NULL, NULL, NULL
};

static int free_calls;

static void
count_free(void *module)
{
    (void)module;
    free_calls++;
}

static PyMethodDef single_methods[] = {
    {"identity", noop, METH_NOARGS, "identity(): the module"},
    {NULL}
};

static PyModuleDef single_def = {
    PyModuleDef_HEAD_INIT, "w6_single", "single-phase doc", sizeof(long), single_methods,
    NULL, NULL, NULL, count_free
};

/* No methods: a module whose functions are bound to it forms a cycle through C objects,
   which x2 does not collect (ADR 0051), so m_free is checked on a module without them. */
static PyModuleDef freeable_def = {
    PyModuleDef_HEAD_INIT, "w6_freeable", NULL, sizeof(long), NULL, NULL, NULL, NULL, count_free
};

static PyObject *
create_freeable(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    return PyModule_Create(&freeable_def);
}

static PyModuleDef api_def = {
    PyModuleDef_HEAD_INIT, "w6_api", NULL, -1, NULL, NULL, NULL, NULL, NULL
};

static PyObject *
create_single(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    PyObject *module = PyModule_Create(&single_def);
    if (module == NULL) {
        return NULL;
    }
    long *state = PyModule_GetState(module);
    if (state == NULL || *state != 0) {
        Py_DECREF(module);
        PyErr_SetString(PyExc_AssertionError, "state not zeroed");
        return NULL;
    }
    *state = 42;
    if (PyModule_GetDef(module) != &single_def) {
        Py_DECREF(module);
        PyErr_SetString(PyExc_AssertionError, "wrong def");
        return NULL;
    }
    void *token = NULL;
    if (PyModule_GetToken(module, &token) < 0 || token != &single_def) {
        Py_DECREF(module);
        PyErr_SetString(PyExc_AssertionError, "wrong token");
        return NULL;
    }
    return module;
}

static PyObject *
single_state(PyObject *self, PyObject *module)
{
    (void)self;
    long *state = PyModule_GetState(module);
    if (state == NULL) {
        return NULL;
    }
    return PyLong_FromLong(*state);
}

static PyObject *
get_free_calls(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    return PyLong_FromLong(free_calls);
}

static PyObject *
create_with_slots(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    return PyModule_Create(&create_with_slots_def);
}

static PyObject *
create_bad_api(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    return PyModule_Create2(&api_def, 1000);
}

static PyObject *
def_init(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    PyObject *result = PyModuleDef_Init(&api_def);
    Py_ssize_t index = api_def.m_base.m_index;
    PyObject *again = PyModuleDef_Init(&api_def);
    return Py_BuildValue("(OOO)",
                         result == (PyObject *)&api_def ? Py_True : Py_False,
                         Py_IS_TYPE(result, &PyModuleDef_Type) ? Py_True : Py_False,
                         (index > 0 && again == result && api_def.m_base.m_index == index)
                             ? Py_True : Py_False);
}

/* ---- PyState_* ---- */

static PyObject *
state_api(PyObject *self, PyObject *module)
{
    (void)self;
    PyObject *before = PyState_FindModule(&single_def);
    if (before == NULL && PyErr_Occurred()) {
        return NULL;
    }
    if (PyState_AddModule(module, &single_def) < 0) {
        return NULL;
    }
    PyObject *found = PyState_FindModule(&single_def);
    int same = found == module;
    if (PyState_RemoveModule(&single_def) < 0) {
        return NULL;
    }
    PyObject *after = PyState_FindModule(&single_def);
    int add_slots = PyState_AddModule(module, &create_with_slots_def);
    PyObject *exc = PyErr_GetRaisedException();
    PyObject *find_slots = PyState_FindModule(&create_with_slots_def);
    PyObject *result = Py_BuildValue("(OOOiOO)", before ? Py_True : Py_False,
                                     same ? Py_True : Py_False, after ? Py_True : Py_False,
                                     add_slots, exc ? exc : Py_None,
                                     find_slots ? Py_True : Py_False);
    Py_XDECREF(exc);
    return result;
}

/* ---- multi-phase: slots and specs ---- */

static int exec_calls;

static int
exec_ok(PyObject *module)
{
    exec_calls++;
    return PyModule_AddIntConstant(module, "EXECUTED", exec_calls);
}

static int
exec_fail_silently(PyObject *module)
{
    (void)module;
    return -1;
}

static int
exec_unreported(PyObject *module)
{
    (void)module;
    PyErr_SetString(PyExc_KeyError, "pending");
    return 0;
}

static PyObject *
create_none(PyObject *spec, PyModuleDef *def)
{
    (void)spec;
    (void)def;
    Py_RETURN_NONE;
}

static PyObject *
create_null(PyObject *spec, PyModuleDef *def)
{
    (void)spec;
    (void)def;
    return NULL;
}

static PyObject *
create_unreported(PyObject *spec, PyModuleDef *def)
{
    (void)spec;
    (void)def;
    PyErr_SetString(PyExc_ValueError, "left behind");
    return PyModule_New("created");
}

static PyObject *
create_custom(PyObject *spec, PyModuleDef *def)
{
    PyObject *name = PyObject_GetAttrString(spec, "name");
    if (name == NULL) {
        return NULL;
    }
    PyObject *module = PyModule_NewObject(name);
    Py_DECREF(name);
    if (module != NULL && PyModule_AddIntConstant(module, "HAS_DEF", def != NULL) < 0) {
        Py_CLEAR(module);
    }
    return module;
}

PyABIInfo_VAR(abi_info);

static PyABIInfo future_abi = {1, 0, PyABIInfo_STABLE | PyABIInfo_GIL, 0, 0x04000000};
static PyABIInfo ft_only_abi = {1, 0, PyABIInfo_FREETHREADED, 0, 0};
static PyABIInfo wrong_minor_abi = {1, 0, PyABIInfo_GIL, 0, 0x030e0000};
static PyABIInfo version_two_abi = {2, 0, 0, 0, 0};

static PyMethodDef slot_methods[] = {
    {"identity", noop, METH_NOARGS, NULL},
    {NULL}
};

static int token_target;

static PySlot slots_ok[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_DATA(Py_mod_doc, "from slots"),
    PySlot_STATIC_DATA(Py_mod_methods, slot_methods),
    PySlot_SIZE(Py_mod_state_size, 24),
    PySlot_DATA(Py_mod_token, &token_target),
    PySlot_FUNC(Py_mod_exec, exec_ok),
    PySlot_END
};
static PySlot slots_no_abi[] = {PySlot_FUNC(Py_mod_exec, exec_ok), PySlot_END};
static PySlot slots_two_exec[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_FUNC(Py_mod_exec, exec_ok),
    PySlot_FUNC(Py_mod_exec, exec_ok),
    PySlot_END
};
static PySlot slots_negative[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_SIZE(Py_mod_state_size, -1), PySlot_END
};
static PySlot slots_unknown[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_tp_doc, "x"), PySlot_END
};
static PySlot slots_huge_id[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(500, "x"), PySlot_END
};
static PySlot slots_optional[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    {.sl_id = 500, .sl_flags = PySlot_OPTIONAL, .sl_ptr = NULL},
    PySlot_END
};
static PySlot slots_end_flags[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    {.sl_id = 0, .sl_flags = PySlot_OPTIONAL, .sl_ptr = NULL}
};
static PySlot slots_dup_doc[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_DATA(Py_mod_doc, "a"),
    PySlot_DATA(Py_mod_doc, "b"),
    PySlot_END
};
static PySlot slots_null_doc[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_mod_doc, NULL), PySlot_END
};
static PySlot slots_methods_not_static[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_mod_methods, slot_methods), PySlot_END
};
static PySlot inner_slots[] = {PySlot_DATA(Py_mod_doc, "nested doc"), PySlot_END};
static PySlot slots_nested[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_slot_subslots, inner_slots), PySlot_END
};
static PySlot deep4[] = {PySlot_DATA(Py_slot_subslots, NULL), PySlot_END};
static PySlot deep3[] = {PySlot_DATA(Py_slot_subslots, deep4), PySlot_END};
static PySlot deep2[] = {PySlot_DATA(Py_slot_subslots, deep3), PySlot_END};
static PySlot deep1[] = {PySlot_DATA(Py_slot_subslots, deep2), PySlot_END};
static PySlot deep0[] = {PySlot_DATA(Py_slot_subslots, deep1), PySlot_END};
static PySlot slots_too_deep[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_slot_subslots, deep0), PySlot_END
};
static PySlot slots_create_none_state[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_FUNC(Py_mod_create, create_none),
    PySlot_SIZE(Py_mod_state_size, 8),
    PySlot_END
};
static PySlot slots_create_none_exec[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_FUNC(Py_mod_create, create_none),
    PySlot_FUNC(Py_mod_exec, exec_ok),
    PySlot_END
};
static PySlot slots_create_none_token[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_FUNC(Py_mod_create, create_none),
    PySlot_DATA(Py_mod_token, &token_target),
    PySlot_END
};
static PySlot slots_create_none_plain[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_FUNC(Py_mod_create, create_none), PySlot_END
};
static PySlot slots_create_null[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_FUNC(Py_mod_create, create_null), PySlot_END
};
static PySlot slots_create_unreported[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_FUNC(Py_mod_create, create_unreported),
    PySlot_END
};
static PySlot slots_create_custom[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_FUNC(Py_mod_create, create_custom), PySlot_END
};
static PySlot slots_exec_silent[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_FUNC(Py_mod_exec, exec_fail_silently), PySlot_END
};
static PySlot slots_exec_unreported[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_FUNC(Py_mod_exec, exec_unreported), PySlot_END
};
static PySlot slots_future_abi[] = {PySlot_DATA(Py_mod_abi, &future_abi), PySlot_END};
static PySlot slots_ft_abi[] = {PySlot_DATA(Py_mod_abi, &ft_only_abi), PySlot_END};
static PySlot slots_minor_abi[] = {PySlot_DATA(Py_mod_abi, &wrong_minor_abi), PySlot_END};
static PySlot slots_v2_abi[] = {PySlot_DATA(Py_mod_abi, &version_two_abi), PySlot_END};
static PySlot slots_null_abi[] = {PySlot_DATA(Py_mod_abi, NULL), PySlot_END};
static PySlot slots_name_mismatch[] = {
    PySlot_DATA(Py_mod_abi, &abi_info), PySlot_DATA(Py_mod_name, "other"), PySlot_END
};

static PySlot *slot_tables[] = {
    slots_ok, slots_no_abi, slots_two_exec, slots_negative, slots_unknown, slots_huge_id,
    slots_optional, slots_end_flags, slots_dup_doc, slots_null_doc, slots_methods_not_static,
    slots_nested, slots_too_deep, slots_create_none_state, slots_create_none_exec,
    slots_create_none_token, slots_create_none_plain, slots_create_null,
    slots_create_unreported, slots_create_custom, slots_exec_silent, slots_exec_unreported,
    slots_future_abi, slots_ft_abi, slots_minor_abi, slots_v2_abi, slots_null_abi,
    slots_name_mismatch,
};

static PyObject *
from_slots(PyObject *self, PyObject *args)
{
    (void)self;
    int which;
    PyObject *spec;
    int execute;
    if (!PyArg_ParseTuple(args, "iOp", &which, &spec, &execute)) {
        return NULL;
    }
    if (which < 0 || which >= (int)(sizeof(slot_tables) / sizeof(slot_tables[0]))) {
        return PyModule_FromSlotsAndSpec(NULL, spec);
    }
    PyObject *module = PyModule_FromSlotsAndSpec(slot_tables[which], spec);
    if (module == NULL || !execute) {
        return module;
    }
    if (PyModule_Check(module) && PyModule_Exec(module) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}

static PyObject *
slots_ok_details(PyObject *self, PyObject *module)
{
    (void)self;
    Py_ssize_t size = -5;
    void *token = NULL;
    if (PyModule_GetStateSize(module, &size) < 0 || PyModule_GetToken(module, &token) < 0) {
        return NULL;
    }
    return Py_BuildValue("(nOO)", size, token == &token_target ? Py_True : Py_False,
                         PyModule_GetDef(module) == NULL ? Py_True : Py_False);
}

/* legacy PyModuleDef with m_slots, created from a spec */

static PyModuleDef_Slot def_slots_ok[] = {
    {Py_mod_exec, exec_ok},
    {Py_mod_exec, exec_ok},
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {Py_mod_gil, Py_MOD_GIL_NOT_USED},
    {0, NULL}
};
static PyModuleDef_Slot def_slots_legacy_ids[] = {
    {2, exec_ok}, {0, NULL}
};
static PyModuleDef_Slot def_slots_bad[] = {{Py_tp_call, NULL}, {0, NULL}};
static PyModuleDef_Slot def_slots_token[] = {{Py_mod_token, &token_target}, {0, NULL}};
static PyModuleDef_Slot def_slots_name[] = {{Py_mod_name, "conflict"}, {0, NULL}};
static PyModuleDef_Slot def_slots_dup_gil[] = {
    {Py_mod_gil, Py_MOD_GIL_USED}, {Py_mod_gil, Py_MOD_GIL_USED}, {0, NULL}
};
static PySlot nested_from_def[] = {PySlot_DATA(Py_mod_doc, "x"), PySlot_END};
static PyModuleDef_Slot def_slots_subslots[] = {{Py_slot_subslots, nested_from_def}, {0, NULL}};
static PyModuleDef_Slot def_slots_create[] = {{Py_mod_create, create_custom}, {0, NULL}};

static PyModuleDef defs[] = {
    {PyModuleDef_HEAD_INIT, "w6_def_ok", "def doc", 16, slot_methods, def_slots_ok, NULL, NULL,
     NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_legacy", NULL, 0, NULL, def_slots_legacy_ids, NULL, NULL,
     NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_bad", NULL, 0, NULL, def_slots_bad, NULL, NULL, NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_token", NULL, 0, NULL, def_slots_token, NULL, NULL, NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_name", NULL, 0, NULL, def_slots_name, NULL, NULL, NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_dup", NULL, 0, NULL, def_slots_dup_gil, NULL, NULL, NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_sub", NULL, 0, NULL, def_slots_subslots, NULL, NULL, NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_neg", NULL, -1, NULL, def_slots_legacy_ids, NULL, NULL,
     NULL},
    {PyModuleDef_HEAD_INIT, "w6_def_create", NULL, 0, NULL, def_slots_create, NULL, NULL, NULL},
};

static PyObject *
from_def(PyObject *self, PyObject *args)
{
    (void)self;
    int which;
    PyObject *spec;
    if (!PyArg_ParseTuple(args, "iO", &which, &spec)) {
        return NULL;
    }
    if (which < 0 || which >= (int)(sizeof(defs) / sizeof(defs[0]))) {
        PyErr_SetString(PyExc_IndexError, "no such def");
        return NULL;
    }
    PyObject *module = PyModule_FromDefAndSpec(&defs[which], spec);
    if (module == NULL) {
        return NULL;
    }
    int def_ok = PyModule_GetDef(module) == &defs[which];
    PyErr_Clear();
    void *state_before = PyModule_GetState(module);
    PyErr_Clear();
    if (PyModule_Check(module) && PyModule_ExecDef(module, &defs[which]) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    void *state_after = PyModule_GetState(module);
    PyErr_Clear();
    PyObject *result = Py_BuildValue("(OOOO)", module, def_ok ? Py_True : Py_False,
                                     state_before == NULL ? Py_True : Py_False,
                                     state_after == NULL ? Py_True : Py_False);
    Py_DECREF(module);
    return result;
}

static PyObject *
exec_twice(PyObject *self, PyObject *spec)
{
    (void)self;
    PyObject *module = PyModule_FromSlotsAndSpec(slots_ok, spec);
    if (module == NULL) {
        return NULL;
    }
    int before = exec_calls;
    int first = PyModule_Exec(module);
    int second = PyModule_Exec(module);
    PyObject *result = Py_BuildValue("(iii)", first, second, exec_calls - before);
    Py_DECREF(module);
    return result;
}

static PyObject *
abi_check(PyObject *self, PyObject *arg)
{
    (void)self;
    long which = PyLong_AsLong(arg);
    PyABIInfo *infos[] = {&abi_info, &future_abi, &ft_only_abi, &wrong_minor_abi,
                          &version_two_abi, NULL};
    if (which < 0 || which > 5) {
        PyErr_SetString(PyExc_IndexError, "no such info");
        return NULL;
    }
    return status(PyABIInfo_Check(infos[which], which == 3 ? NULL : "abimod"));
}

/* ---- import API ---- */

static PyObject *
import_module(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyImport_ImportModule(PyUnicode_AsUTF8(arg));
}

static PyObject *
import_import(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyImport_Import(arg);
}

static PyObject *
import_level(PyObject *self, PyObject *args)
{
    (void)self;
    PyObject *name, *globals, *fromlist;
    int level;
    if (!PyArg_ParseTuple(args, "OOOi", &name, &globals, &fromlist, &level)) {
        return NULL;
    }
    if (globals == Py_None) {
        globals = NULL;
    }
    if (name == Py_None) {
        name = NULL;
    }
    return PyImport_ImportModuleLevelObject(name, globals, NULL, fromlist, level);
}

static PyObject *
import_level_string(PyObject *self, PyObject *args)
{
    (void)self;
    const char *name;
    PyObject *globals, *fromlist;
    int level;
    if (!PyArg_ParseTuple(args, "sOOi", &name, &globals, &fromlist, &level)) {
        return NULL;
    }
    return PyImport_ImportModuleLevel(name, globals == Py_None ? NULL : globals, NULL, fromlist,
                                      level);
}

static PyObject *
add_module(PyObject *self, PyObject *arg)
{
    (void)self;
    PyObject *strong = PyImport_AddModuleRef(PyUnicode_AsUTF8(arg));
    if (strong == NULL) {
        return NULL;
    }
    PyObject *weak = PyImport_AddModule(PyUnicode_AsUTF8(arg));
    PyObject *object = PyImport_AddModuleObject(arg);
    PyObject *result = Py_BuildValue("(OOO)", strong, weak == strong ? Py_True : Py_False,
                                     object == strong ? Py_True : Py_False);
    Py_DECREF(strong);
    return result;
}

static PyObject *
get_module(PyObject *self, PyObject *arg)
{
    (void)self;
    return null_or_none(PyImport_GetModule(arg));
}

static PyObject *
module_dict_is_sys_modules(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    PyObject *modules = PyImport_GetModuleDict();
    PyObject *sys_modules = PySys_GetObject("modules");
    return PyBool_FromLong(modules != NULL && modules == sys_modules);
}

static PyObject *
reload_module(PyObject *self, PyObject *arg)
{
    (void)self;
    return PyImport_ReloadModule(arg);
}

static PyObject *
exec_code_module(PyObject *self, PyObject *args)
{
    (void)self;
    const char *name;
    PyObject *code;
    const char *path = NULL;
    if (!PyArg_ParseTuple(args, "sO|z", &name, &code, &path)) {
        return NULL;
    }
    if (path == NULL) {
        return PyImport_ExecCodeModule(name, code);
    }
    return PyImport_ExecCodeModuleEx(name, code, path);
}

static PyObject *
magic(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    return Py_BuildValue("(ls)", PyImport_GetMagicNumber(), PyImport_GetMagicTag());
}

static PyObject *
import_frozen(PyObject *self, PyObject *arg)
{
    (void)self;
    return status(PyImport_ImportFrozenModuleObject(arg));
}

static PyObject *
import_attr(PyObject *self, PyObject *args)
{
    (void)self;
    const char *module, *attr;
    if (!PyArg_ParseTuple(args, "ss", &module, &attr)) {
        return NULL;
    }
    return PyImport_ImportModuleAttrString(module, attr);
}

/* ---- sys API ---- */

static PyObject *
sys_get_object(PyObject *self, PyObject *arg)
{
    (void)self;
    return borrowed(PySys_GetObject(PyUnicode_AsUTF8(arg)));
}

static PyObject *
sys_set_object(PyObject *self, PyObject *args)
{
    (void)self;
    const char *name;
    PyObject *value;
    if (!PyArg_ParseTuple(args, "sO", &name, &value)) {
        return NULL;
    }
    return status(PySys_SetObject(name, value == Py_Ellipsis ? NULL : value));
}

static PyObject *
sys_get_attr(PyObject *self, PyObject *arg)
{
    (void)self;
    return PySys_GetAttr(arg);
}

static PyObject *
sys_get_attr_string(PyObject *self, PyObject *arg)
{
    (void)self;
    return PySys_GetAttrString(PyUnicode_AsUTF8(arg));
}

static PyObject *
sys_get_optional(PyObject *self, PyObject *arg)
{
    (void)self;
    PyObject *value = Py_Ellipsis;
    int found = PyUnicode_Check(arg) ? PySys_GetOptionalAttrString(PyUnicode_AsUTF8(arg), &value)
                                     : PySys_GetOptionalAttr(arg, &value);
    if (found < 0) {
        return value == NULL ? NULL : PyUnicode_FromString("value not cleared");
    }
    PyObject *result = Py_BuildValue("(iO)", found, value ? value : Py_None);
    Py_XDECREF(value);
    return result;
}

static PyObject *
sys_get_optional_object(PyObject *self, PyObject *arg)
{
    (void)self;
    PyObject *value = Py_Ellipsis;
    int found = PySys_GetOptionalAttr(arg, &value);
    if (found < 0) {
        return value == NULL ? NULL : PyUnicode_FromString("value not cleared");
    }
    PyObject *result = Py_BuildValue("(iO)", found, value ? value : Py_None);
    Py_XDECREF(value);
    return result;
}

static PyObject *
sys_write(PyObject *self, PyObject *args)
{
    (void)self;
    int which, number;
    const char *text;
    if (!PyArg_ParseTuple(args, "isi", &which, &text, &number)) {
        return NULL;
    }
    PyErr_SetString(PyExc_LookupError, "kept");
    switch (which) {
        case 0: PySys_WriteStdout("out %s %d|", text, number); break;
        case 1: PySys_WriteStderr("err %s %d|", text, number); break;
        case 2: PySys_FormatStdout("fmt %s %d %R|", text, number, Py_None); break;
        default: PySys_FormatStderr("fmt %s %d %R|", text, number, Py_True); break;
    }
    PyObject *exc = PyErr_GetRaisedException();
    return exc;
}

static PyObject *
sys_write_long(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    char text[1200];
    memset(text, 'x', sizeof(text) - 1);
    text[sizeof(text) - 1] = '\0';
    PySys_WriteStdout("%s", text);
    Py_RETURN_NONE;
}

static int
c_audit_hook(const char *event, PyObject *args, void *data)
{
    if (strncmp(event, "w6.", 3) != 0) {
        return 0;
    }
    PyObject *log = (PyObject *)data;
    PyObject *entry = Py_BuildValue("(sO)", event, args);
    if (entry == NULL) {
        return -1;
    }
    int result = PyList_Append(log, entry);
    Py_DECREF(entry);
    if (result == 0 && strcmp(event, "w6.block") == 0) {
        PyErr_SetString(PyExc_PermissionError, "blocked by C hook");
        return -1;
    }
    return result;
}

static PyObject *audit_log;

static PyObject *
add_audit_hook(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    (void)self;
    if (audit_log == NULL) {
        audit_log = PyList_New(0);
        if (audit_log == NULL) {
            return NULL;
        }
    }
    if (PySys_AddAuditHook(c_audit_hook, audit_log) < 0) {
        return NULL;
    }
    return Py_NewRef(audit_log);
}

static PyObject *
audit(PyObject *self, PyObject *args)
{
    (void)self;
    const char *event;
    int number;
    if (!PyArg_ParseTuple(args, "si", &event, &number)) {
        return NULL;
    }
    return status(PySys_Audit(event, "(is)", number, "text"));
}

static PyObject *
audit_tuple(PyObject *self, PyObject *args)
{
    (void)self;
    const char *event;
    PyObject *payload;
    if (!PyArg_ParseTuple(args, "sO", &event, &payload)) {
        return NULL;
    }
    return status(PySys_AuditTuple(event, payload == Py_None ? NULL : payload));
}

static PyMethodDef methods[] = {
    {"get_dict", get_dict, METH_O, NULL},
    {"get_name", get_name, METH_O, NULL},
    {"get_name_object", get_name_object, METH_O, NULL},
    {"get_filename_object", get_filename_object, METH_O, NULL},
    {"get_def_is_null", get_def_is_null, METH_O, NULL},
    {"get_state_is_null", get_state_is_null, METH_O, NULL},
    {"get_state_size", get_state_size, METH_O, NULL},
    {"get_token_is_null", get_token_is_null, METH_O, NULL},
    {"new_module", new_module, METH_O, NULL},
    {"new_module_object", new_module_object, METH_O, NULL},
    {"exec_module", exec_module_api, METH_O, NULL},
    {"add_things", add_things, METH_O, NULL},
    {"add_object_errors", add_object_errors, METH_O, NULL},
    {"create_single", create_single, METH_NOARGS, NULL},
    {"single_state", single_state, METH_O, NULL},
    {"free_calls", get_free_calls, METH_NOARGS, NULL},
    {"create_freeable", create_freeable, METH_NOARGS, NULL},
    {"create_with_slots", create_with_slots, METH_NOARGS, NULL},
    {"create_bad_api", create_bad_api, METH_NOARGS, NULL},
    {"def_init", def_init, METH_NOARGS, NULL},
    {"state_api", state_api, METH_O, NULL},
    {"from_slots", from_slots, METH_VARARGS, NULL},
    {"slots_ok_details", slots_ok_details, METH_O, NULL},
    {"from_def", from_def, METH_VARARGS, NULL},
    {"exec_twice", exec_twice, METH_O, NULL},
    {"abi_check", abi_check, METH_O, NULL},
    {"import_module", import_module, METH_O, NULL},
    {"import_import", import_import, METH_O, NULL},
    {"import_level", import_level, METH_VARARGS, NULL},
    {"import_level_string", import_level_string, METH_VARARGS, NULL},
    {"add_module", add_module, METH_O, NULL},
    {"get_module", get_module, METH_O, NULL},
    {"module_dict_is_sys_modules", module_dict_is_sys_modules, METH_NOARGS, NULL},
    {"reload_module", reload_module, METH_O, NULL},
    {"exec_code_module", exec_code_module, METH_VARARGS, NULL},
    {"magic", magic, METH_NOARGS, NULL},
    {"import_frozen", import_frozen, METH_O, NULL},
    {"import_attr", import_attr, METH_VARARGS, NULL},
    {"sys_get_object", sys_get_object, METH_O, NULL},
    {"sys_set_object", sys_set_object, METH_VARARGS, NULL},
    {"sys_get_attr", sys_get_attr, METH_O, NULL},
    {"sys_get_attr_string", sys_get_attr_string, METH_O, NULL},
    {"sys_get_optional", sys_get_optional, METH_O, NULL},
    {"sys_get_optional_object", sys_get_optional_object, METH_O, NULL},
    {"sys_write", sys_write, METH_VARARGS, NULL},
    {"sys_write_long", sys_write_long, METH_NOARGS, NULL},
    {"add_audit_hook", add_audit_hook, METH_NOARGS, NULL},
    {"audit", audit, METH_VARARGS, NULL},
    {"audit_tuple", audit_tuple, METH_VARARGS, NULL},
    {NULL}
};

static int
module_exec(PyObject *module)
{
    return PyModule_AddStringConstant(module, "KIND", "multi-phase");
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, module_exec},
    {Py_mod_gil, Py_MOD_GIL_NOT_USED},
    {0, NULL}
};

static PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "w6_module", "W6 module/import/sys tests", 0, methods,
    module_slots, NULL, NULL, NULL
};

PyMODINIT_FUNC
PyInit_w6_module(void)
{
    return PyModuleDef_Init(&module_def);
}
