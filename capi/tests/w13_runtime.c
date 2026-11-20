/* Wrappers over the runtime C API (contract area W13): thread and interpreter state, the GIL
   functions, evaluation and compilation, code and frame objects, context variables, the
   PyOS_* helpers and pending calls.  The module attribute NULL stands for a NULL argument.
   Object results are returned as is; the anomalies "NULL without an exception" and "a result
   with an exception set" are reported as strings so the scripts print them. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <frameobject.h>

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
            return PyUnicode_FromFormat("<rc %lld with exception set>", rc);
        }
        return NULL;
    }
    return PyLong_FromLongLong(rc);
}

/* ---- thread and interpreter state ------------------------------------------------------ */

static PyObject *
state_facts(PyObject *self, PyObject *unused)
{
    PyThreadState *tstate = PyThreadState_Get();
    PyInterpreterState *interp = PyThreadState_GetInterpreter(tstate);
    PyObject *dict = PyThreadState_GetDict();
    return Py_BuildValue(
        "(KLiiiiik)", (unsigned long long)PyThreadState_GetID(tstate),
        (long long)PyInterpreterState_GetID(interp), interp == PyInterpreterState_Main(),
        interp == PyInterpreterState_Get(), PyThreadState_GetUnchecked() == tstate,
        dict != NULL && PyDict_Check(dict) && dict == PyThreadState_GetDict(),
        PyGILState_Check(), PyThread_get_thread_ident());
}

static PyObject *
interp_id_null(PyObject *self, PyObject *unused)
{
    return int_result(PyInterpreterState_GetID(NULL));
}

static PyObject *
gil_cycle(PyObject *self, PyObject *unused)
{
    PyThreadState *main = PyThreadState_Get();
    PyGILState_STATE held = PyGILState_Ensure();
    PyGILState_Release(held);
    PyThreadState *saved = PyEval_SaveThread();
    int released = PyThreadState_GetUnchecked() == NULL && PyGILState_Check() == 0;
    PyGILState_STATE ensured = PyGILState_Ensure();
    int current = PyThreadState_GetUnchecked() == main;
    PyGILState_Release(ensured);
    int released_again = PyThreadState_GetUnchecked() == NULL;
    PyEval_RestoreThread(saved);
    return Py_BuildValue("(iiiiiii)", saved == main, held, released, ensured, current,
                         released_again, PyThreadState_GetUnchecked() == main);
}

static PyObject *
set_async_exc(PyObject *self, PyObject *args)
{
    unsigned long ident;
    PyObject *exc;
    if (!PyArg_ParseTuple(args, "kO", &ident, &exc)) {
        return NULL;
    }
    return int_result(PyThreadState_SetAsyncExc(ident, A(exc)));
}

static PyObject *
recursion(PyObject *self, PyObject *arg)
{
    int old = Py_GetRecursionLimit();
    Py_SetRecursionLimit((int)PyLong_AsLong(arg));
    int now = Py_GetRecursionLimit();
    Py_SetRecursionLimit(old);
    if (Py_EnterRecursiveCall(" in w13") != 0) {
        return NULL;
    }
    Py_LeaveRecursiveCall();
    return Py_BuildValue("(ii)", old, now);
}

static PyObject *
locks(PyObject *self, PyObject *unused)
{
    PyMutex m = {0};
    int before = PyMutex_IsLocked(&m);
    PyMutex_Lock(&m);
    int during = PyMutex_IsLocked(&m);
    PyMutex_Unlock(&m);
    PyThread_type_lock lock = PyThread_allocate_lock();
    int first = PyThread_acquire_lock(lock, WAIT_LOCK);
    int second = PyThread_acquire_lock(lock, NOWAIT_LOCK);
    int timed = PyThread_acquire_lock_timed(lock, 1000, 0);
    PyThread_release_lock(lock);
    int again = PyThread_acquire_lock_timed(lock, 0, 0);
    PyThread_release_lock(lock);
    PyThread_free_lock(lock);
    Py_tss_t key = Py_tss_NEEDS_INIT;
    int created = PyThread_tss_create(&key);
    int value = 5;
    PyThread_tss_set(&key, &value);
    int same = PyThread_tss_get(&key) == &value;
    PyThread_tss_delete(&key);
    return Py_BuildValue("(iiiiiiiiii)", before, during, PyMutex_IsLocked(&m), first, second,
                         timed, again, created, same, PyThread_tss_is_created(&key));
}

/* ---- pending calls ------------------------------------------------------------------------ */

static int
pending(void *arg)
{
    PyObject *callable = (PyObject *)arg;
    PyObject *r = PyObject_CallNoArgs(callable);
    Py_DECREF(callable);
    if (r == NULL) {
        return -1;
    }
    Py_DECREF(r);
    return 0;
}

static PyObject *
add_pending(PyObject *self, PyObject *callable)
{
    Py_INCREF(callable);
    if (Py_AddPendingCall(pending, callable) != 0) {
        Py_DECREF(callable);
        return PyLong_FromLong(-1);
    }
    return PyLong_FromLong(0);
}

static PyObject *
make_pending(PyObject *self, PyObject *unused)
{
    return int_result(Py_MakePendingCalls());
}

/* ---- the current frame -------------------------------------------------------------------- */

static PyObject *
frame_facts(PyObject *self, PyObject *unused)
{
    PyObject *globals = PyEval_GetGlobals();
    PyObject *locals = PyEval_GetFrameLocals();
    if (locals == NULL) {
        return NULL;
    }
    PyFrameObject *frame = PyEval_GetFrame();
    PyCodeObject *code = PyFrame_GetCode(frame);
    PyObject *builtins = PyEval_GetFrameBuiltins();
    PyObject *result = Py_BuildValue(
        "(OOOOii)", globals, locals, PyEval_GetBuiltins(), code->co_name,
        PyFrame_GetLineNumber(frame), builtins == PyEval_GetBuiltins());
    Py_DECREF(code);
    Py_DECREF(locals);
    Py_DECREF(builtins);
    return result;
}

static PyObject *
frame_var(PyObject *self, PyObject *args)
{
    const char *name;
    if (!PyArg_ParseTuple(args, "s", &name)) {
        return NULL;
    }
    PyFrameObject *frame = PyEval_GetFrame();
    return obj_result(PyFrame_GetVarString(frame, name));
}

static PyObject *
func_name(PyObject *self, PyObject *arg)
{
    return Py_BuildValue("(ss)", PyEval_GetFuncName(arg), PyEval_GetFuncDesc(arg));
}

/* ---- evaluation and compilation ------------------------------------------------------------ */

static PyObject *
eval_code(PyObject *self, PyObject *args)
{
    PyObject *code, *globals, *locals;
    if (!PyArg_ParseTuple(args, "OOO", &code, &globals, &locals)) {
        return NULL;
    }
    return obj_result(PyEval_EvalCode(code, globals, A(locals)));
}

static PyObject *
compile_string(PyObject *self, PyObject *args)
{
    const char *source, *filename;
    int start;
    if (!PyArg_ParseTuple(args, "ysi", &source, &filename, &start)) {
        return NULL;
    }
    return obj_result(Py_CompileString(source, filename, start));
}

static PyObject *
run_string(PyObject *self, PyObject *args)
{
    const char *source;
    int start;
    PyObject *globals, *locals;
    if (!PyArg_ParseTuple(args, "yiOO", &source, &start, &globals, &locals)) {
        return NULL;
    }
    return obj_result(PyRun_String(source, start, globals, A(locals)));
}

static PyObject *
run_simple(PyObject *self, PyObject *arg)
{
    return int_result(PyRun_SimpleString(PyBytes_AsString(arg)));
}

/* ---- code and frame objects ----------------------------------------------------------------- */

static PyObject *
code_new_empty(PyObject *self, PyObject *args)
{
    const char *filename, *name;
    int line;
    if (!PyArg_ParseTuple(args, "ssi", &filename, &name, &line)) {
        return NULL;
    }
    return obj_result((PyObject *)PyCode_NewEmpty(filename, name, line));
}

static PyObject *
addr2line(PyObject *self, PyObject *args)
{
    PyObject *code;
    int addr;
    if (!PyArg_ParseTuple(args, "Oi", &code, &addr)) {
        return NULL;
    }
    return PyLong_FromLong(PyCode_Addr2Line((PyCodeObject *)code, addr));
}

static PyObject *
code_fields(PyObject *self, PyObject *arg)
{
    PyCodeObject *code = (PyCodeObject *)arg;
    return Py_BuildValue("(iiiiOOO)", code->co_argcount, code->co_posonlyargcount,
                         code->co_kwonlyargcount, code->co_firstlineno, code->co_name,
                         code->co_qualname, code->co_filename);
}

static PyObject *
code_new(PyObject *self, PyObject *args)
{
    int argcount, posonly, kwonly, nlocals, stacksize, flags, line;
    PyObject *bytecode, *consts, *names, *varnames, *freevars, *cellvars, *filename, *name,
        *qualname, *linetable, *exceptiontable;
    if (!PyArg_ParseTuple(args, "iiiiiiOOOOOOOOOiOO", &argcount, &posonly, &kwonly, &nlocals,
                          &stacksize, &flags, &bytecode, &consts, &names, &varnames, &freevars,
                          &cellvars, &filename, &name, &qualname, &line, &linetable,
                          &exceptiontable)) {
        return NULL;
    }
    return obj_result((PyObject *)PyUnstable_Code_NewWithPosOnlyArgs(
        argcount, posonly, kwonly, nlocals, stacksize, flags, A(bytecode), A(consts), A(names),
        A(varnames), A(freevars), A(cellvars), A(filename), A(name), A(qualname), line,
        A(linetable), A(exceptiontable)));
}

static PyObject *
frame_new(PyObject *self, PyObject *args)
{
    PyObject *code, *globals, *locals;
    if (!PyArg_ParseTuple(args, "OOO", &code, &globals, &locals)) {
        return NULL;
    }
    PyFrameObject *frame =
        PyFrame_New(PyThreadState_Get(), (PyCodeObject *)code, globals, A(locals));
    if (frame == NULL) {
        return NULL;
    }
    PyObject *back = (PyObject *)PyFrame_GetBack(frame);
    PyCodeObject *fcode = PyFrame_GetCode(frame);
    PyObject *fglobals = PyFrame_GetGlobals(frame);
    PyObject *fbuiltins = PyFrame_GetBuiltins(frame);
    PyObject *result = Py_BuildValue(
        "(OiiiiO)", frame, PyFrame_GetLineNumber(frame), back == NULL,
        (PyObject *)fcode == code, fglobals == globals,
        fbuiltins == PyEval_GetBuiltins() ? Py_True : Py_False);
    Py_XDECREF(back);
    Py_DECREF(fcode);
    Py_DECREF(fglobals);
    Py_DECREF(fbuiltins);
    Py_DECREF(frame);
    return result;
}

/* ---- context variables ---------------------------------------------------------------------- */

static PyObject *
ctxvar_new(PyObject *self, PyObject *args)
{
    const char *name;
    PyObject *def;
    if (!PyArg_ParseTuple(args, "sO", &name, &def)) {
        return NULL;
    }
    return obj_result(PyContextVar_New(name, A(def)));
}

static PyObject *
ctxvar_get(PyObject *self, PyObject *args)
{
    PyObject *var, *def, *value = NULL;
    if (!PyArg_ParseTuple(args, "OO", &var, &def)) {
        return NULL;
    }
    if (PyContextVar_Get(var, A(def), &value) < 0) {
        return NULL;
    }
    if (value == NULL) {
        return PyUnicode_FromString("<missing>");
    }
    return value;
}

static PyObject *
ctxvar_set(PyObject *self, PyObject *args)
{
    PyObject *var, *value;
    if (!PyArg_ParseTuple(args, "OO", &var, &value)) {
        return NULL;
    }
    return obj_result(PyContextVar_Set(var, value));
}

static PyObject *
ctxvar_reset(PyObject *self, PyObject *args)
{
    PyObject *var, *token;
    if (!PyArg_ParseTuple(args, "OO", &var, &token)) {
        return NULL;
    }
    return int_result(PyContextVar_Reset(var, token));
}

static PyObject *
context_new(PyObject *self, PyObject *unused)
{
    return obj_result(PyContext_New());
}

static PyObject *
context_copy(PyObject *self, PyObject *arg)
{
    return obj_result(PyContext_Copy(arg));
}

static PyObject *
context_copy_current(PyObject *self, PyObject *unused)
{
    return obj_result(PyContext_CopyCurrent());
}

static PyObject *
context_enter(PyObject *self, PyObject *arg)
{
    return int_result(PyContext_Enter(arg));
}

static PyObject *
context_exit(PyObject *self, PyObject *arg)
{
    return int_result(PyContext_Exit(arg));
}

static PyObject *
context_types(PyObject *self, PyObject *unused)
{
    return Py_BuildValue("(OOO)", (PyObject *)&PyContext_Type, (PyObject *)&PyContextVar_Type,
                         (PyObject *)&PyContextToken_Type);
}

/* Collect before entering the Python scheduler: a Python wrapper would move the native
   scan floor and could keep the task step's unrooted previous context alive. */
static PyObject *
collect_then_schedule(PyObject *pair, PyObject *args, PyObject *kwargs)
{
    PyObject *collected = PyObject_CallNoArgs(PyTuple_GET_ITEM(pair, 0));
    if (collected == NULL) {
        return NULL;
    }
    Py_DECREF(collected);
    return PyObject_Call(PyTuple_GET_ITEM(pair, 1), args, kwargs);
}

static PyMethodDef schedule = {
    "call_soon", _PyCFunction_CAST(collect_then_schedule), METH_VARARGS | METH_KEYWORDS, NULL,
};

static PyObject *
before_call_soon(PyObject *module, PyObject *args)
{
    if (PyTuple_Size(args) != 2) {
        PyErr_SetString(PyExc_TypeError, "expected collector and scheduler");
        return NULL;
    }
    return PyCFunction_New(&schedule, args);
}

/* ---- PyOS and hashing ----------------------------------------------------------------------- */

static PyObject *
fspath(PyObject *self, PyObject *arg)
{
    return obj_result(PyOS_FSPath(arg));
}

static PyObject *
hash_buffer(PyObject *self, PyObject *arg)
{
    return PyLong_FromSsize_t(Py_HashBuffer(PyBytes_AS_STRING(arg), PyBytes_GET_SIZE(arg)));
}

static PyObject *
runtime_strings(PyObject *self, PyObject *unused)
{
    const PyHash_FuncDef *def = PyHash_GetFuncDef();
    return Py_BuildValue("(sksii)", Py_GetPlatform(), Py_Version, def->name, def->hash_bits,
                         def->seed_bits);
}

static PyMethodDef methods[] = {
    {"state_facts", state_facts, METH_NOARGS, NULL},
    {"interp_id_null", interp_id_null, METH_NOARGS, NULL},
    {"gil_cycle", gil_cycle, METH_NOARGS, NULL},
    {"set_async_exc", set_async_exc, METH_VARARGS, NULL},
    {"recursion", recursion, METH_O, NULL},
    {"locks", locks, METH_NOARGS, NULL},
    {"add_pending", add_pending, METH_O, NULL},
    {"make_pending", make_pending, METH_NOARGS, NULL},
    {"frame_facts", frame_facts, METH_NOARGS, NULL},
    {"frame_var", frame_var, METH_VARARGS, NULL},
    {"func_name", func_name, METH_O, NULL},
    {"eval_code", eval_code, METH_VARARGS, NULL},
    {"compile_string", compile_string, METH_VARARGS, NULL},
    {"run_string", run_string, METH_VARARGS, NULL},
    {"run_simple", run_simple, METH_O, NULL},
    {"code_new_empty", code_new_empty, METH_VARARGS, NULL},
    {"addr2line", addr2line, METH_VARARGS, NULL},
    {"code_fields", code_fields, METH_O, NULL},
    {"code_new", code_new, METH_VARARGS, NULL},
    {"frame_new", frame_new, METH_VARARGS, NULL},
    {"ctxvar_new", ctxvar_new, METH_VARARGS, NULL},
    {"ctxvar_get", ctxvar_get, METH_VARARGS, NULL},
    {"ctxvar_set", ctxvar_set, METH_VARARGS, NULL},
    {"ctxvar_reset", ctxvar_reset, METH_VARARGS, NULL},
    {"context_new", context_new, METH_NOARGS, NULL},
    {"context_copy", context_copy, METH_O, NULL},
    {"context_copy_current", context_copy_current, METH_NOARGS, NULL},
    {"context_enter", context_enter, METH_O, NULL},
    {"context_exit", context_exit, METH_O, NULL},
    {"context_types", context_types, METH_NOARGS, NULL},
    {"before_call_soon", before_call_soon, METH_VARARGS, NULL},
    {"fspath", fspath, METH_O, NULL},
    {"hash_buffer", hash_buffer, METH_O, NULL},
    {"runtime_strings", runtime_strings, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "w13_runtime", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w13_runtime(void)
{
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    null_sentinel = PyList_New(0);
    if (null_sentinel == NULL || PyModule_AddObjectRef(module, "NULL", null_sentinel) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
