/* C API threads: a C thread calling back into Python through PyGILState_Ensure, threads
   started with PyThread_start_new_thread, Py_BEGIN_ALLOW_THREADS really releasing the GIL
   (two Python threads inside one C function overlap; a buffer stays valid while other threads
   allocate and collect), per-thread PyThreadState and its dict, Py_AddPendingCall from a C
   thread, PyThread locks and thread-specific storage across threads. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <pthread.h>
#include <stdatomic.h>
#include <unistd.h>

/* ---- a C thread calling Python ---------------------------------------------------- */

typedef struct {
    PyObject *callable;
    long count;
    long done;
    int nested_locked;
} CallbackJob;

static void *
callback_thread(void *raw)
{
    CallbackJob *job = (CallbackJob *)raw;
    PyGILState_STATE outer = PyGILState_Ensure();
    /* Nested Ensure on a thread that holds the GIL reports LOCKED. */
    PyGILState_STATE inner = PyGILState_Ensure();
    job->nested_locked = inner == PyGILState_LOCKED && PyGILState_Check();
    PyGILState_Release(inner);
    for (long i = 0; i < job->count; i++) {
        PyObject *result = PyObject_CallFunction(job->callable, "l", i);
        if (result == NULL) {
            PyErr_Print();
            break;
        }
        Py_DECREF(result);
        job->done++;
    }
    PyGILState_Release(outer);
    return NULL;
}

static PyObject *
call_from_c_thread(PyObject *module, PyObject *args)
{
    CallbackJob job = {NULL, 0, 0, 0};
    if (!PyArg_ParseTuple(args, "Ol", &job.callable, &job.count)) {
        return NULL;
    }
    pthread_t thread;
    if (pthread_create(&thread, NULL, callback_thread, &job) != 0) {
        PyErr_SetString(PyExc_RuntimeError, "pthread_create failed");
        return NULL;
    }
    Py_BEGIN_ALLOW_THREADS
    pthread_join(thread, NULL);
    Py_END_ALLOW_THREADS
    return Py_BuildValue("(li)", job.done, job.nested_locked);
}

/* ---- PyThread_start_new_thread and PyThread locks ---------------------------------- */

typedef struct {
    PyObject *callable;
    PyThread_type_lock finished;
    unsigned long ident;
} StartJob;

static void
started_thread(void *raw)
{
    StartJob *job = (StartJob *)raw;
    PyGILState_STATE state = PyGILState_Ensure();
    job->ident = PyThread_get_thread_ident();
    PyObject *result = PyObject_CallNoArgs(job->callable);
    if (result == NULL) {
        PyErr_Print();
    }
    Py_XDECREF(result);
    PyGILState_Release(state);
    PyThread_release_lock(job->finished);
}

static PyObject *
start_new_thread(PyObject *module, PyObject *callable)
{
    StartJob job = {callable, PyThread_allocate_lock(), 0};
    if (job.finished == NULL) {
        return PyErr_NoMemory();
    }
    PyThread_acquire_lock(job.finished, WAIT_LOCK);
    unsigned long started = PyThread_start_new_thread(started_thread, &job);
    if (started == PYTHREAD_INVALID_THREAD_ID) {
        PyThread_free_lock(job.finished);
        PyErr_SetString(PyExc_RuntimeError, "can't start new thread");
        return NULL;
    }
    int acquired;
    Py_BEGIN_ALLOW_THREADS
    acquired = PyThread_acquire_lock_timed(job.finished, 10 * 1000 * 1000, 0);
    Py_END_ALLOW_THREADS
    PyThread_free_lock(job.finished);
    return Py_BuildValue("(iO)", acquired == PY_LOCK_ACQUIRED,
                         job.ident == started ? Py_True : Py_False);
}

/* ---- Py_BEGIN_ALLOW_THREADS ---------------------------------------------------------- */

static PyObject *
sleep_released(PyObject *module, PyObject *arg)
{
    long ms = PyLong_AsLong(arg);
    if (ms == -1 && PyErr_Occurred()) {
        return NULL;
    }
    Py_BEGIN_ALLOW_THREADS
    usleep((useconds_t)ms * 1000);
    Py_END_ALLOW_THREADS
    Py_RETURN_NONE;
}

static PyObject *
sum_released(PyObject *module, PyObject *args)
{
    /* Sums a buffer `rounds` times with the GIL released (numpy's pattern): the exporter keeps
       the memory while the view is held, whatever other threads do meanwhile. */
    PyObject *obj;
    long rounds;
    if (!PyArg_ParseTuple(args, "Ol", &obj, &rounds)) {
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(obj, &view, PyBUF_SIMPLE) < 0) {
        return NULL;
    }
    unsigned long long total = 0;
    Py_BEGIN_ALLOW_THREADS
    const unsigned char *bytes = (const unsigned char *)view.buf;
    for (long r = 0; r < rounds; r++) {
        for (Py_ssize_t i = 0; i < view.len; i++) {
            total += bytes[i];
        }
    }
    Py_END_ALLOW_THREADS
    PyBuffer_Release(&view);
    return PyLong_FromUnsignedLongLong(total);
}

/* ---- per-thread state ------------------------------------------------------------ */

static PyObject *
tstate_info(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyThreadState *tstate = PyThreadState_Get();
    PyObject *dict = PyThreadState_GetDict();
    if (dict == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "no thread state dict");
        return NULL;
    }
    PyObject *mark = PyDict_GetItemString(dict, "t_threads.mark");
    if (mark == NULL) {
        PyObject *fresh = PyLong_FromUnsignedLongLong(PyThreadState_GetID(tstate));
        if (fresh == NULL || PyDict_SetItemString(dict, "t_threads.mark", fresh) < 0) {
            Py_XDECREF(fresh);
            return NULL;
        }
        Py_DECREF(fresh);
        mark = PyDict_GetItemString(dict, "t_threads.mark");
    }
    int same = PyGILState_GetThisThreadState() == tstate;
    return Py_BuildValue("(KOii)", (unsigned long long)PyThreadState_GetID(tstate), mark,
                         same, PyGILState_Check());
}

/* ---- Py_AddPendingCall from a C thread ----------------------------------------------- */

static PyObject *pending_callable = NULL;

static int
run_pending(void *Py_UNUSED(arg))
{
    PyObject *result = PyObject_CallNoArgs(pending_callable);
    Py_CLEAR(pending_callable);
    if (result == NULL) {
        return -1;
    }
    Py_DECREF(result);
    return 0;
}

static void *
pending_thread(void *Py_UNUSED(arg))
{
    while (Py_AddPendingCall(run_pending, NULL) < 0) {
        usleep(1000);
    }
    return NULL;
}

static PyObject *
add_pending_from_thread(PyObject *module, PyObject *callable)
{
    Py_XSETREF(pending_callable, Py_NewRef(callable));
    pthread_t thread;
    if (pthread_create(&thread, NULL, pending_thread, NULL) != 0) {
        PyErr_SetString(PyExc_RuntimeError, "pthread_create failed");
        return NULL;
    }
    Py_BEGIN_ALLOW_THREADS
    pthread_join(thread, NULL);
    Py_END_ALLOW_THREADS
    Py_RETURN_NONE;
}

/* Keep one call in flight until the main thread accepts it inside its hot loop.
   Retrying covers a worker scheduled before the loop starts, without letting the
   worker acquire the GIL (a GIL request would itself make the trace poll). */
enum { SPIN_RETRY, SPIN_QUEUED, SPIN_DONE };
static atomic_int spin_pending = SPIN_DONE;
static atomic_int spin_stop;
static pthread_t spin_worker;
static int spin_started;
static PyObject *spin_callback;

static int
run_spin_pending(void *Py_UNUSED(arg))
{
    if (atomic_load(&spin_stop)) {
        return 0;
    }
    PyObject *result = PyObject_CallNoArgs(spin_callback);
    int failed = result == NULL;
    int retry = result == Py_False;
    Py_XDECREF(result);
    if (!retry) {
        Py_CLEAR(spin_callback);
    }
    atomic_store(&spin_pending, retry ? SPIN_RETRY : SPIN_DONE);
    return failed ? -1 : 0;
}

static void *
spin_pending_thread(void *Py_UNUSED(arg))
{
    for (int attempt = 0; attempt < 5000 && !atomic_load(&spin_stop); attempt++) {
        int state = atomic_load(&spin_pending);
        if (state == SPIN_DONE) {
            break;
        }
        if (state == SPIN_RETRY) {
            atomic_store(&spin_pending, SPIN_QUEUED);
            if (Py_AddPendingCall(run_spin_pending, NULL) < 0) {
                atomic_store(&spin_pending, SPIN_RETRY);
            }
        }
        usleep(1000);
    }
    return NULL;
}

static PyObject *
start_spin_pending(PyObject *module, PyObject *callable)
{
    if (spin_started) {
        PyErr_SetString(PyExc_RuntimeError, "pending call worker already started");
        return NULL;
    }
    spin_callback = Py_NewRef(callable);
    atomic_store(&spin_pending, SPIN_RETRY);
    atomic_store(&spin_stop, 0);
    if (pthread_create(&spin_worker, NULL, spin_pending_thread, NULL) != 0) {
        Py_CLEAR(spin_callback);
        PyErr_SetString(PyExc_RuntimeError, "pthread_create failed");
        return NULL;
    }
    spin_started = 1;
    Py_RETURN_NONE;
}

static PyObject *
finish_spin_pending(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    if (spin_started) {
        atomic_store(&spin_stop, 1);
        /* The worker never takes the GIL; no thread-switch poll is needed to join it. */
        pthread_join(spin_worker, NULL);
        spin_started = 0;
        Py_CLEAR(spin_callback);
        /* On failure the call may still be queued. Drain it after making it a no-op. */
        if (Py_MakePendingCalls() < 0) {
            return NULL;
        }
    }
    Py_RETURN_NONE;
}

/* ---- thread-specific storage and a lock across threads --------------------------- */

static Py_tss_t tss_key = Py_tss_NEEDS_INIT;

typedef struct {
    PyThread_type_lock go;
    void *seen_before;
    void *seen_after;
} TssJob;

static void *
tss_thread(void *raw)
{
    TssJob *job = (TssJob *)raw;
    PyThread_acquire_lock(job->go, WAIT_LOCK);
    job->seen_before = PyThread_tss_get(&tss_key);
    PyThread_tss_set(&tss_key, (void *)0x2);
    job->seen_after = PyThread_tss_get(&tss_key);
    PyThread_release_lock(job->go);
    return NULL;
}

static PyObject *
tss_and_lock(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    if (!PyThread_tss_is_created(&tss_key) && PyThread_tss_create(&tss_key) != 0) {
        return PyErr_NoMemory();
    }
    PyThread_tss_set(&tss_key, (void *)0x1);
    TssJob job = {PyThread_allocate_lock(), NULL, NULL};
    PyThread_acquire_lock(job.go, WAIT_LOCK);
    pthread_t thread;
    if (pthread_create(&thread, NULL, tss_thread, &job) != 0) {
        PyErr_SetString(PyExc_RuntimeError, "pthread_create failed");
        return NULL;
    }
    /* The thread blocks on the lock until this thread releases it. */
    int blocked = PyThread_acquire_lock(job.go, NOWAIT_LOCK) == 0;
    PyThread_release_lock(job.go);
    Py_BEGIN_ALLOW_THREADS
    pthread_join(thread, NULL);
    Py_END_ALLOW_THREADS
    PyThread_free_lock(job.go);
    void *mine = PyThread_tss_get(&tss_key);
    return Py_BuildValue("(iiii)", blocked, job.seen_before == NULL, job.seen_after == (void *)0x2,
                         mine == (void *)0x1);
}

static PyMethodDef methods[] = {
    {"call_from_c_thread", call_from_c_thread, METH_VARARGS, NULL},
    {"start_new_thread", start_new_thread, METH_O, NULL},
    {"sleep_released", sleep_released, METH_O, NULL},
    {"sum_released", sum_released, METH_VARARGS, NULL},
    {"tstate_info", tstate_info, METH_NOARGS, NULL},
    {"add_pending_from_thread", add_pending_from_thread, METH_O, NULL},
    {"start_spin_pending", start_spin_pending, METH_O, NULL},
    {"finish_spin_pending", finish_spin_pending, METH_NOARGS, NULL},
    {"tss_and_lock", tss_and_lock, METH_NOARGS, NULL},
    {NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_threads",
    .m_size = -1,
    .m_methods = methods,
};

PyMODINIT_FUNC
PyInit_t_threads(void)
{
    return PyModule_Create(&module_def);
}
