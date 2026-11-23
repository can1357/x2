/* The sys.monitoring C API (cpython/monitoring.h): PyMonitoring_EnterScope filling a state
   array from the tools' global event sets, refreshed only when the monitoring version moves,
   and the PyMonitoring_Fire*Event functions calling the registered callbacks with a code-like
   object, DISABLE handling, errors and the pending exception of the exception events. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* The ungrouped events (PY_START .. RERAISE) have a state each in CPython's global table;
   C_RETURN and C_RAISE get theirs from set_active. */
#define SCOPED_EVENTS 16
#define ALL_EVENTS 19

static PyMonitoringState states[ALL_EVENTS];
static uint64_t version;

/* enter(): PyMonitoring_EnterScope over the ungrouped events, then ExitScope; the tuple of
   `active` masks of all states. */
static PyObject *
enter(PyObject *module, PyObject *unused)
{
    uint8_t events[SCOPED_EVENTS];
    for (int i = 0; i < SCOPED_EVENTS; i++) {
        events[i] = (uint8_t)i;
    }
    if (PyMonitoring_EnterScope(states, &version, events, SCOPED_EVENTS) < 0) {
        return NULL;
    }
    if (PyMonitoring_ExitScope() < 0) {
        return NULL;
    }
    PyObject *result = PyTuple_New(ALL_EVENTS);
    if (result == NULL) {
        return NULL;
    }
    for (int i = 0; i < ALL_EVENTS; i++) {
        PyTuple_SET_ITEM(result, i, PyLong_FromLong(states[i].active));
    }
    return result;
}

/* set_active(event, mask): overwrites one state's `active` mask. */
static PyObject *
set_active(PyObject *module, PyObject *args)
{
    int event, mask;
    if (!PyArg_ParseTuple(args, "ii", &event, &mask)) {
        return NULL;
    }
    if (event < 0 || event >= ALL_EVENTS) {
        PyErr_SetString(PyExc_ValueError, "event out of range");
        return NULL;
    }
    states[event].active = (uint8_t)mask;
    Py_RETURN_NONE;
}

/* fire(event, codelike, offset, a=None, b=None, exc=None): makes `exc` pending (when not
   None), fires `event` through the header's inline PyMonitoring_Fire*Event (event 18: the
   deprecated _PyMonitoring_FireBranchEvent), and returns (status, active mask afterwards,
   the exception pending afterwards or None). */
static PyObject *
fire(PyObject *module, PyObject *args, PyObject *kwargs)
{
    static char *keywords[] = {"event", "codelike", "offset", "a", "b", "exc", NULL};
    int event, offset;
    PyObject *codelike, *a = Py_None, *b = Py_None, *exc = Py_None;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "iOi|OOO", keywords, &event, &codelike,
                                     &offset, &a, &b, &exc)) {
        return NULL;
    }
    if (event < 0 || event >= ALL_EVENTS) {
        PyErr_SetString(PyExc_ValueError, "event out of range");
        return NULL;
    }
    PyMonitoringState *state = &states[event];
    if (exc != Py_None) {
        PyErr_SetRaisedException(Py_NewRef(exc));
    }
    int status;
    switch (event) {
    case PY_MONITORING_EVENT_PY_START:
        status = PyMonitoring_FirePyStartEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_PY_RESUME:
        status = PyMonitoring_FirePyResumeEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_PY_RETURN:
        status = PyMonitoring_FirePyReturnEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_PY_YIELD:
        status = PyMonitoring_FirePyYieldEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_CALL:
        status = PyMonitoring_FireCallEvent(state, codelike, offset, a, b);
        break;
    case PY_MONITORING_EVENT_LINE:
        status = PyMonitoring_FireLineEvent(state, codelike, offset, (int)PyLong_AsLong(a));
        break;
    case PY_MONITORING_EVENT_JUMP:
        status = PyMonitoring_FireJumpEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_BRANCH_LEFT:
        status = PyMonitoring_FireBranchLeftEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_BRANCH_RIGHT:
        status = PyMonitoring_FireBranchRightEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_STOP_ITERATION:
        status = PyMonitoring_FireStopIterationEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_RAISE:
        status = PyMonitoring_FireRaiseEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_EXCEPTION_HANDLED:
        status = PyMonitoring_FireExceptionHandledEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_PY_UNWIND:
        status = PyMonitoring_FirePyUnwindEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_PY_THROW:
        status = PyMonitoring_FirePyThrowEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_RERAISE:
        status = PyMonitoring_FireReraiseEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_C_RETURN:
        status = PyMonitoring_FireCReturnEvent(state, codelike, offset, a);
        break;
    case PY_MONITORING_EVENT_C_RAISE:
        status = PyMonitoring_FireCRaiseEvent(state, codelike, offset);
        break;
    case PY_MONITORING_EVENT_BRANCH:
        if (!state->active) {
            status = 0;
            break;
        }
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
        status = _PyMonitoring_FireBranchEvent(state, codelike, offset, a);
#pragma GCC diagnostic pop
        break;
    default:
        PyErr_SetString(PyExc_ValueError, "no Fire function for this event");
        return NULL;
    }
    PyObject *pending = PyErr_GetRaisedException();
    PyObject *result = Py_BuildValue("(iiO)", status, state->active,
                                     pending == NULL ? Py_None : pending);
    Py_XDECREF(pending);
    return result;
}

static PyMethodDef methods[] = {
    {"enter", enter, METH_NOARGS, NULL},
    {"set_active", set_active, METH_VARARGS, NULL},
    {"fire", _PyCFunction_CAST(fire), METH_VARARGS | METH_KEYWORDS, NULL},
    {NULL, NULL, 0, NULL}
};

static PyModuleDef_Slot slots[] = {
    {0, NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_monitoring",
    .m_size = 0,
    .m_methods = methods,
    .m_slots = slots,
};

PyMODINIT_FUNC
PyInit_t_monitoring(void)
{
    return PyModuleDef_Init(&module_def);
}
