/* The memory and object-allocation C API (contract area W2): PyMem_Raw*, PyMem_*, the
   PyObject_Malloc family and its allocator domains/hooks, PyObject_Init/_PyObject_New*,
   the GC allocation and tracking functions, PyType_GenericAlloc/GenericNew, finalizers
   called from deallocators, managed and computed instance dicts, PyGC_*, the object visitor
   and PyTraceMalloc_Track.  Every function returns deterministic values (bools, counts,
   messages), never addresses. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>
#include <string.h>

/* ---- helpers --------------------------------------------------------------------------- */

/* The pending exception as "Type: message" (cleared), or None. */
static PyObject *
take_error(void)
{
    PyObject *exc = PyErr_GetRaisedException();
    if (exc == NULL) {
        Py_RETURN_NONE;
    }
    PyObject *r = PyUnicode_FromFormat("%s: %S", Py_TYPE(exc)->tp_name, exc);
    Py_DECREF(exc);
    return r;
}

static PyObject *log_list = NULL;

static void
log_event(const char *text)
{
    PyObject *exc = PyErr_GetRaisedException();
    PyObject *s = PyUnicode_FromString(text);
    if (s != NULL) {
        if (PyList_Append(log_list, s) < 0) {
            PyErr_Clear();
        }
        Py_DECREF(s);
    }
    else {
        PyErr_Clear();
    }
    PyErr_SetRaisedException(exc);
}

static PyObject *
take_log(PyObject *self, PyObject *unused)
{
    PyObject *r = PyList_GetSlice(log_list, 0, PyList_GET_SIZE(log_list));
    if (r != NULL && PyList_SetSlice(log_list, 0, PyList_GET_SIZE(log_list), NULL) < 0) {
        Py_DECREF(r);
        return NULL;
    }
    return r;
}

/* ---- raw memory ------------------------------------------------------------------------ */

static int
check_block(void *p, size_t n, int zeroed)
{
    if (p == NULL) {
        return 0;
    }
    if (((uintptr_t)p & 7) != 0) {
        return 0;
    }
    unsigned char *b = p;
    for (size_t i = 0; i < n; i++) {
        if (zeroed && b[i] != 0) {
            return 0;
        }
    }
    memset(p, 0xAB, n);
    return 1;
}

/* Each family: malloc(0)/calloc(0,0) non-NULL and distinct, malloc/calloc/realloc keep data,
   oversize requests NULL without an exception. */
static PyObject *
mem_family(PyObject *self, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    void *(*m)(size_t);
    void *(*c)(size_t, size_t);
    void *(*r)(void *, size_t);
    void (*f)(void *);
    switch (which) {
    case 0: m = PyMem_RawMalloc; c = PyMem_RawCalloc; r = PyMem_RawRealloc; f = PyMem_RawFree; break;
    case 1: m = PyMem_Malloc; c = PyMem_Calloc; r = PyMem_Realloc; f = PyMem_Free; break;
    default: m = PyObject_Malloc; c = PyObject_Calloc; r = PyObject_Realloc; f = PyObject_Free; break;
    }
    void *z1 = m(0), *z2 = m(0), *z3 = c(0, 0), *z4 = c(0, 5);
    int zero_ok = z1 && z2 && z3 && z4 && z1 != z2;
    f(z1); f(z2); f(z3); f(z4);
    void *a = m(100);
    int malloc_ok = check_block(a, 100, 0);
    void *b = c(10, 10);
    int calloc_ok = check_block(b, 100, 1);
    void *a2 = r(a, 5000);
    int realloc_ok = a2 != NULL && ((unsigned char *)a2)[0] == 0xAB && ((unsigned char *)a2)[99] == 0xAB;
    void *a3 = r(a2, 0);
    int shrink_ok = a3 != NULL;
    f(a3);
    f(b);
    void *n = r(NULL, 16);
    int realloc_null_ok = n != NULL;
    f(n);
    f(NULL);
    int big_ok = m((size_t)PY_SSIZE_T_MAX + 1) == NULL
        && c(2, (size_t)PY_SSIZE_T_MAX) == NULL
        && c((size_t)PY_SSIZE_T_MAX, 2) == NULL;
    void *keep = m(8);
    int big_realloc_ok = r(keep, (size_t)PY_SSIZE_T_MAX + 1) == NULL;
    f(keep);
    int no_error = !PyErr_Occurred();
    return Py_BuildValue("{s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i}", "zero", zero_ok,
                         "malloc", malloc_ok, "calloc", calloc_ok, "realloc", realloc_ok,
                         "shrink", shrink_ok, "realloc_null", realloc_null_ok, "big", big_ok,
                         "big_realloc", big_realloc_ok, "no_error", no_error);
}

/* ---- allocator hooks ------------------------------------------------------------------- */

typedef struct {
    PyMemAllocatorEx wrapped;
    long mallocs, callocs, reallocs, frees;
} hook_t;

static hook_t hooks[3];

static void *
hook_malloc(void *ctx, size_t n)
{
    hook_t *h = ctx;
    h->mallocs++;
    return h->wrapped.malloc(h->wrapped.ctx, n);
}

static void *
hook_calloc(void *ctx, size_t m, size_t n)
{
    hook_t *h = ctx;
    h->callocs++;
    return h->wrapped.calloc(h->wrapped.ctx, m, n);
}

static void *
hook_realloc(void *ctx, void *p, size_t n)
{
    hook_t *h = ctx;
    h->reallocs++;
    return h->wrapped.realloc(h->wrapped.ctx, p, n);
}

static void
hook_free(void *ctx, void *p)
{
    hook_t *h = ctx;
    h->frees++;
    h->wrapped.free(h->wrapped.ctx, p);
}

/* Hooks every domain, runs one malloc/calloc/realloc/free per family plus an object
   allocation, restores the allocators and returns the per-domain counts. */
static PyObject *
hook_counts(PyObject *self, PyObject *unused)
{
    PyMemAllocatorDomain domains[3] = {PYMEM_DOMAIN_RAW, PYMEM_DOMAIN_MEM, PYMEM_DOMAIN_OBJ};
    for (int i = 0; i < 3; i++) {
        memset(&hooks[i], 0, sizeof(hooks[i]));
        PyMem_GetAllocator(domains[i], &hooks[i].wrapped);
        PyMemAllocatorEx mine = {&hooks[i], hook_malloc, hook_calloc, hook_realloc, hook_free};
        PyMem_SetAllocator(domains[i], &mine);
    }
    PyMemAllocatorEx probe;
    PyMem_GetAllocator(PYMEM_DOMAIN_MEM, &probe);
    int get_ok = probe.ctx == &hooks[1] && probe.malloc == hook_malloc;
    void *p = PyMem_RawMalloc(4); p = PyMem_RawRealloc(p, 8); PyMem_RawFree(p);
    PyMem_RawFree(PyMem_RawCalloc(2, 2));
    p = PyMem_Malloc(4); p = PyMem_Realloc(p, 8); PyMem_Free(p);
    PyMem_Free(PyMem_Calloc(2, 2));
    p = PyObject_Malloc(4); p = PyObject_Realloc(p, 8); PyObject_Free(p);
    PyObject_Free(PyObject_Calloc(2, 2));
    for (int i = 0; i < 3; i++) {
        PyMem_SetAllocator(domains[i], &hooks[i].wrapped);
    }
    PyMemAllocatorEx bad;
    memset(&bad, 0x5A, sizeof(bad));
    PyMem_GetAllocator((PyMemAllocatorDomain)7, &bad);
    int bad_ok = bad.ctx == NULL && bad.malloc == NULL && bad.calloc == NULL
        && bad.realloc == NULL && bad.free == NULL;
    PyObject *counts = PyList_New(0);
    if (counts == NULL) {
        return NULL;
    }
    for (int i = 0; i < 3; i++) {
        /* object frees and allocations of the runtime itself may add to the counts: report
           whether each kind was seen at least once */
        PyObject *t = Py_BuildValue("(iiii)", hooks[i].mallocs >= 1, hooks[i].callocs >= 1,
                                    hooks[i].reallocs >= 1, hooks[i].frees >= 2);
        if (t == NULL || PyList_Append(counts, t) < 0) {
            Py_XDECREF(t);
            Py_DECREF(counts);
            return NULL;
        }
        Py_DECREF(t);
    }
    return Py_BuildValue("(Nii)", counts, get_ok, bad_ok);
}

static PyObject *
arena(PyObject *self, PyObject *unused)
{
    PyObjectArenaAllocator a;
    memset(&a, 0, sizeof(a));
    PyObject_GetArenaAllocator(&a);
    int ok = a.alloc != NULL && a.free != NULL;
    if (ok) {
        void *block = a.alloc(a.ctx, 1 << 16);
        ok = block != NULL;
        if (ok) {
            memset(block, 1, 1 << 16);
            a.free(a.ctx, block, 1 << 16);
        }
    }
    PyObject_SetArenaAllocator(&a);
    PyObjectArenaAllocator b;
    PyObject_GetArenaAllocator(&b);
    return PyBool_FromLong(ok && b.alloc == a.alloc && b.free == a.free && b.ctx == a.ctx);
}

/* ---- types ----------------------------------------------------------------------------- */

typedef struct {
    PyObject_HEAD
    long value;
} PlainObject;

static PyTypeObject Plain_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w2_alloc.Plain",
    .tp_basicsize = sizeof(PlainObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
};

typedef struct {
    PyObject_VAR_HEAD
    long items[1];
} VarObject;

static PyTypeObject Var_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w2_alloc.Var",
    .tp_basicsize = offsetof(VarObject, items),
    .tp_itemsize = sizeof(long),
    .tp_flags = Py_TPFLAGS_DEFAULT,
};

typedef struct {
    PyObject_HEAD
    PyObject *dict;
    PyObject *weakreflist;
    PyObject *payload;
    int resurrect;
} ThingObject;

static PyObject *resurrected = NULL;

static int
Thing_traverse(PyObject *op, visitproc visit, void *arg)
{
    ThingObject *self = (ThingObject *)op;
    Py_VISIT(Py_TYPE(op));
    Py_VISIT(self->dict);
    Py_VISIT(self->payload);
    return 0;
}

static int
Thing_clear(PyObject *op)
{
    ThingObject *self = (ThingObject *)op;
    Py_CLEAR(self->dict);
    Py_CLEAR(self->payload);
    return 0;
}

static void
Thing_finalize(PyObject *op)
{
    ThingObject *self = (ThingObject *)op;
    log_event(self->resurrect ? "finalize (resurrect)" : "finalize");
    if (self->resurrect) {
        self->resurrect = 0;
        Py_XSETREF(resurrected, Py_NewRef(op));
    }
}

static void
Thing_dealloc(PyObject *op)
{
    ThingObject *self = (ThingObject *)op;
    if (PyObject_CallFinalizerFromDealloc(op) < 0) {
        /* resurrected; not logged: x2 runs tp_finalize of an object that crossed into Python
           before tp_dealloc, at a safe point, and keeps a resurrected object without calling
           tp_dealloc (ADR 0051) */
        return;
    }
    log_event(PyObject_GC_IsFinalized(op) ? "dealloc (finalized)" : "dealloc");
    PyObject_GC_UnTrack(op);
    if (self->weakreflist != NULL) {
        PyObject_ClearWeakRefs(op);
    }
    Thing_clear(op);
    Py_TYPE(op)->tp_free(op);
}

static PyObject *
Thing_is_tracked(PyObject *op, PyObject *unused)
{
    return PyBool_FromLong(PyObject_GC_IsTracked(op));
}

static PyObject *
Thing_set_resurrect(PyObject *op, PyObject *unused)
{
    ((ThingObject *)op)->resurrect = 1;
    Py_RETURN_NONE;
}

static PyMethodDef Thing_methods[] = {
    {"is_tracked", Thing_is_tracked, METH_NOARGS, NULL},
    {"set_resurrect", Thing_set_resurrect, METH_NOARGS, NULL},
    {NULL},
};

static PyGetSetDef Thing_getset[] = {
    {"__dict__", PyObject_GenericGetDict, PyObject_GenericSetDict, NULL, NULL},
    {NULL},
};

static PyTypeObject Thing_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w2_alloc.Thing",
    .tp_basicsize = sizeof(ThingObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_BASETYPE,
    .tp_traverse = Thing_traverse,
    .tp_clear = Thing_clear,
    .tp_finalize = Thing_finalize,
    .tp_dealloc = Thing_dealloc,
    .tp_dictoffset = offsetof(ThingObject, dict),
    .tp_weaklistoffset = offsetof(ThingObject, weakreflist),
    .tp_methods = Thing_methods,
    .tp_getset = Thing_getset,
    .tp_alloc = PyType_GenericAlloc,
    .tp_new = PyType_GenericNew,
    .tp_free = PyObject_GC_Del,
};

/* A heap type with a managed dict, as Cython's function type. */
static int
Managed_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(op));
    return PyObject_VisitManagedDict(op, visit, arg);
}

static int
Managed_clear(PyObject *op)
{
    PyObject_ClearManagedDict(op);
    return 0;
}

static void
Managed_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    Managed_clear(op);
    tp->tp_free(op);
    Py_DECREF(tp);
}

static PyObject *
Managed_clear_dict(PyObject *op, PyObject *unused)
{
    PyObject_ClearManagedDict(op);
    Py_RETURN_NONE;
}

static int visit_seen;

static int
count_visit(PyObject *op, void *arg)
{
    if (PyDict_Check(op)) {
        visit_seen++;
    }
    return 0;
}

static PyObject *
Managed_visit_dict(PyObject *op, PyObject *unused)
{
    visit_seen = 0;
    int rc = PyObject_VisitManagedDict(op, count_visit, NULL);
    return Py_BuildValue("(ii)", rc, visit_seen);
}

static PyMethodDef Managed_methods[] = {
    {"clear_dict", Managed_clear_dict, METH_NOARGS, NULL},
    {"visit_dict", Managed_visit_dict, METH_NOARGS, NULL},
    {NULL},
};

static PyGetSetDef Managed_getset[] = {
    {"__dict__", PyObject_GenericGetDict, PyObject_GenericSetDict, NULL, NULL},
    {NULL},
};

static PyType_Slot Managed_slots[] = {
    {Py_tp_traverse, Managed_traverse},
    {Py_tp_clear, Managed_clear},
    {Py_tp_dealloc, Managed_dealloc},
    {Py_tp_methods, Managed_methods},
    {Py_tp_getset, Managed_getset},
    {0, NULL},
};

static PyType_Spec Managed_spec = {
    .name = "w2_alloc.Managed",
    .basicsize = sizeof(PyObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_MANAGED_DICT
             | Py_TPFLAGS_BASETYPE,
    .slots = Managed_slots,
};

static PyObject *Managed_Type = NULL;

/* ---- object allocation ----------------------------------------------------------------- */

static PyObject *
new_plain(PyObject *self, PyObject *arg)
{
    PlainObject *op = PyObject_New(PlainObject, &Plain_Type);
    if (op == NULL) {
        return NULL;
    }
    op->value = PyLong_AsLong(arg);
    return (PyObject *)op;
}

static PyObject *
plain_value(PyObject *self, PyObject *arg)
{
    if (!PyObject_TypeCheck(arg, &Plain_Type)) {
        PyErr_SetString(PyExc_TypeError, "not a Plain");
        return NULL;
    }
    return PyLong_FromLong(((PlainObject *)arg)->value);
}

/* PyObject_Malloc + PyObject_Init / PyObject_InitVar, as numpy's scalar allocator. */
static PyObject *
init_raw(PyObject *self, PyObject *arg)
{
    long n = PyLong_AsLong(arg);
    if (n < 0) {
        PlainObject *op = PyObject_Malloc(sizeof(PlainObject));
        PyObject *r = PyObject_Init((PyObject *)op, &Plain_Type);
        if (r != NULL) {
            op->value = -n;
        }
        return r;
    }
    VarObject *op = PyObject_Malloc(Var_Type.tp_basicsize + (size_t)n * sizeof(long));
    PyVarObject *r = PyObject_InitVar((PyVarObject *)op, &Var_Type, n);
    if (r != NULL) {
        for (long i = 0; i < n; i++) {
            op->items[i] = i * i;
        }
    }
    return (PyObject *)r;
}

static PyObject *
init_null(PyObject *self, PyObject *unused)
{
    PyObject *r = PyObject_Init(NULL, &Plain_Type);
    PyObject *e1 = r == NULL ? take_error() : Py_NewRef(Py_None);
    PyVarObject *v = PyObject_InitVar(NULL, &Var_Type, 3);
    PyObject *e2 = v == NULL ? take_error() : Py_NewRef(Py_None);
    return Py_BuildValue("(NN)", e1, e2);
}

static PyObject *
new_var(PyObject *self, PyObject *arg)
{
    Py_ssize_t n = PyLong_AsSsize_t(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    VarObject *op = PyObject_NewVar(VarObject, &Var_Type, n);
    if (op == NULL) {
        return take_error();
    }
    for (Py_ssize_t i = 0; i < n; i++) {
        op->items[i] = (long)(i + 1);
    }
    return (PyObject *)op;
}

static PyObject *
var_items(PyObject *self, PyObject *arg)
{
    if (!PyObject_TypeCheck(arg, &Var_Type)) {
        PyErr_SetString(PyExc_TypeError, "not a Var");
        return NULL;
    }
    VarObject *op = (VarObject *)arg;
    PyObject *r = PyList_New(0);
    for (Py_ssize_t i = 0; r != NULL && i < Py_SIZE(op); i++) {
        PyObject *item = PyLong_FromLong(op->items[i]);
        if (item == NULL || PyList_Append(r, item) < 0) {
            Py_XDECREF(item);
            Py_CLEAR(r);
            break;
        }
        Py_DECREF(item);
    }
    return r;
}

/* _PyObject_GC_New / NewVar / Resize / Track / UnTrack / Del on Thing and a GC var type. */
static PyTypeObject GCVar_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w2_alloc.GCVar",
    .tp_basicsize = offsetof(VarObject, items),
    .tp_itemsize = sizeof(long),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC,
    .tp_traverse = (traverseproc)Thing_traverse,
    .tp_free = PyObject_GC_Del,
};

static int
gcvar_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(op));
    return 0;
}

static void
gcvar_dealloc(PyObject *op)
{
    PyObject_GC_UnTrack(op);
    Py_TYPE(op)->tp_free(op);
}

static PyObject *
gc_cycle(PyObject *self, PyObject *unused)
{
    ThingObject *t = PyObject_GC_New(ThingObject, &Thing_Type);
    if (t == NULL) {
        return NULL;
    }
    t->dict = NULL;
    t->weakreflist = NULL;
    t->payload = NULL;
    t->resurrect = 0;
    int a = PyObject_GC_IsTracked((PyObject *)t);
    PyObject_GC_Track(t);
    int b = PyObject_GC_IsTracked((PyObject *)t);
    PyObject_GC_UnTrack(t);
    PyObject_GC_UnTrack(t);
    int c = PyObject_GC_IsTracked((PyObject *)t);
    int fin = PyObject_GC_IsFinalized((PyObject *)t);
    int is_gc = PyObject_IS_GC((PyObject *)t);
    PyObject_GC_Del(t);

    VarObject *v = PyObject_GC_NewVar(VarObject, &GCVar_Type, 2);
    if (v == NULL) {
        return NULL;
    }
    v->items[0] = 7;
    v->items[1] = 8;
    Py_ssize_t s1 = Py_SIZE(v);
    VarObject *w = PyObject_GC_Resize(VarObject, v, 50);
    if (w == NULL) {
        PyObject_GC_Del(v);
        return NULL;
    }
    int kept = w->items[0] == 7 && w->items[1] == 8;
    Py_ssize_t s2 = Py_SIZE(w);
    w->items[49] = 1;
    PyObject_GC_Track(w);
    int tracked = PyObject_GC_IsTracked((PyObject *)w);
    Py_DECREF(w);

    PyObject *x = PyUnstable_Object_GC_NewWithExtraData(&Thing_Type, 64);
    if (x == NULL) {
        return NULL;
    }
    int zeroed = 1;
    for (size_t i = sizeof(PyObject); i < sizeof(ThingObject) + 64; i++) {
        zeroed &= ((unsigned char *)x)[i] == 0;
    }
    int extra_tracked = PyObject_GC_IsTracked(x);
    PyObject_GC_Del(x);

    VarObject *neg = PyObject_GC_NewVar(VarObject, &GCVar_Type, -1);
    PyObject *neg_error = neg == NULL ? take_error() : Py_NewRef(Py_None);
    return Py_BuildValue("{s:i,s:i,s:i,s:i,s:i,s:n,s:n,s:i,s:i,s:i,s:i,s:N}",
                         "new_tracked", a, "after_track", b, "after_untrack", c,
                         "finalized", fin, "is_gc", is_gc, "size", s1, "resized", s2,
                         "kept", kept, "tracked", tracked, "extra_zeroed", zeroed,
                         "extra_tracked", extra_tracked, "negative", neg_error);
}

static PyObject *
generic_alloc(PyObject *self, PyObject *arg)
{
    PyObject *t = PyType_GenericNew(&Thing_Type, NULL, NULL);
    if (t == NULL) {
        return NULL;
    }
    ThingObject *th = (ThingObject *)t;
    int zero = th->dict == NULL && th->weakreflist == NULL && th->payload == NULL;
    int tracked = PyObject_GC_IsTracked(t);
    int refcnt = Py_REFCNT(t) == 1;
    Py_DECREF(t);
    PyObject *p = PyType_GenericAlloc(&Plain_Type, 0);
    if (p == NULL) {
        return NULL;
    }
    int plain_zero = ((PlainObject *)p)->value == 0;
    int plain_tracked = PyObject_GC_IsTracked(p);
    int plain_is_gc = PyObject_IS_GC(p);
    Py_DECREF(p);
    PyObject *v = PyType_GenericAlloc(&Var_Type, 3);
    if (v == NULL) {
        return NULL;
    }
    Py_ssize_t vsize = Py_SIZE(v);
    int vzero = 1;
    for (int i = 0; i < 4; i++) {
        vzero &= ((VarObject *)v)->items[i] == 0;
    }
    Py_DECREF(v);
    return Py_BuildValue("{s:i,s:i,s:i,s:i,s:i,s:i,s:n,s:i}", "zero", zero, "tracked", tracked,
                         "refcnt", refcnt, "plain_zero", plain_zero,
                         "plain_tracked", plain_tracked, "plain_is_gc", plain_is_gc,
                         "var_size", vsize, "var_zero", vzero);
}

static PyObject *
make_thing(PyObject *self, PyObject *arg)
{
    PyObject *t = Thing_Type.tp_alloc(&Thing_Type, 0);
    if (t == NULL) {
        return NULL;
    }
    ((ThingObject *)t)->payload = Py_NewRef(arg);
    return t;
}

static PyObject *
take_resurrected(PyObject *self, PyObject *unused)
{
    PyObject *r = resurrected;
    resurrected = NULL;
    if (r == NULL) {
        Py_RETURN_NONE;
    }
    return r;
}

/* PyObject_CallFinalizer: runs tp_finalize once for a GC object. */
static PyObject *
call_finalizer(PyObject *self, PyObject *arg)
{
    PyObject_CallFinalizer(arg);
    PyObject_CallFinalizer(arg);
    return PyBool_FromLong(PyObject_GC_IsFinalized(arg));
}

/* ---- dicts ----------------------------------------------------------------------------- */

static PyObject *
dict_ptr(PyObject *self, PyObject *arg)
{
    PyObject **p = _PyObject_GetDictPtr(arg);
    if (PyErr_Occurred()) {
        return take_error();
    }
    if (p == NULL) {
        return PyUnicode_FromString("no slot");
    }
    if (*p == NULL) {
        return PyUnicode_FromString("empty slot");
    }
    return PyDict_Copy(*p);
}

static PyObject *
get_dict(PyObject *self, PyObject *arg)
{
    PyObject *d = PyObject_GenericGetDict(arg, NULL);
    if (d == NULL) {
        return take_error();
    }
    PyObject *again = PyObject_GenericGetDict(arg, NULL);
    int same = again == d;
    Py_XDECREF(again);
    return Py_BuildValue("(Ni)", d, same);
}

static PyObject *
set_dict(PyObject *self, PyObject *args)
{
    PyObject *obj, *value;
    if (!PyArg_ParseTuple(args, "OO", &obj, &value)) {
        return NULL;
    }
    int rc = PyObject_GenericSetDict(obj, value == Py_Ellipsis ? NULL : value, NULL);
    if (rc < 0) {
        return take_error();
    }
    return PyLong_FromLong(rc);
}

/* ---- weak references, gc ------------------------------------------------------------- */

static PyObject *
supports_weakrefs(PyObject *self, PyObject *arg)
{
    if (!PyType_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "type expected");
        return NULL;
    }
    return PyBool_FromLong(PyType_SUPPORTS_WEAKREFS((PyTypeObject *)arg));
}

static PyObject *
is_gc(PyObject *self, PyObject *arg)
{
    return PyBool_FromLong(PyObject_IS_GC(arg));
}

static PyObject *
clear_weakrefs_live(PyObject *self, PyObject *arg)
{
    PyObject_ClearWeakRefs(arg);
    return take_error();
}

static PyObject *
gc_state(PyObject *self, PyObject *unused)
{
    int was = PyGC_IsEnabled();
    int d1 = PyGC_Disable();
    int d2 = PyGC_Disable();
    int off = PyGC_IsEnabled();
    Py_ssize_t collected_off = PyGC_Collect();
    int e1 = PyGC_Enable();
    int e2 = PyGC_Enable();
    int on = PyGC_IsEnabled();
    PyErr_SetString(PyExc_KeyError, "kept");
    Py_ssize_t collected = PyGC_Collect();
    PyObject *kept = take_error();
    if (!was) {
        PyGC_Disable();
    }
    return Py_BuildValue("{s:i,s:i,s:i,s:i,s:n,s:i,s:i,s:i,s:i,s:N}", "was", was,
                         "disable1", d1, "disable2", d2, "off", off,
                         "collected_off", collected_off, "enable1", e1, "enable2", e2,
                         "on", on, "collected_nonneg", collected >= 0, "kept", kept);
}

typedef struct {
    PyObject *type;
    long count;
    long limit;
    long calls;
} visit_state;

static int
visitor(PyObject *op, void *arg)
{
    visit_state *s = arg;
    s->calls++;
    if ((PyObject *)Py_TYPE(op) == s->type) {
        s->count++;
        if (s->limit > 0 && s->count >= s->limit) {
            return 0;
        }
    }
    return 1;
}

static PyObject *
visit_objects(PyObject *self, PyObject *args)
{
    visit_state s = {NULL, 0, 0, 0};
    if (!PyArg_ParseTuple(args, "Ol", &s.type, &s.limit)) {
        return NULL;
    }
    int enabled = PyGC_IsEnabled();
    PyUnstable_GC_VisitObjects(visitor, &s);
    return Py_BuildValue("(lii)", s.count, s.calls > 0, PyGC_IsEnabled() == enabled);
}

static PyObject *
tracemalloc_track(PyObject *self, PyObject *unused)
{
    static char buffer[64];
    int t1 = PyTraceMalloc_Track(5, (uintptr_t)buffer, sizeof(buffer));
    int t2 = PyTraceMalloc_Track(5, (uintptr_t)buffer, 2 * sizeof(buffer));
    int u1 = PyTraceMalloc_Untrack(5, (uintptr_t)buffer);
    int u2 = PyTraceMalloc_Untrack(5, (uintptr_t)buffer);
    return Py_BuildValue("(iiii)", t1, t2, u1, u2);
}

static PyMethodDef methods[] = {
    {"take_log", take_log, METH_NOARGS, NULL},
    {"mem_family", mem_family, METH_O, NULL},
    {"hook_counts", hook_counts, METH_NOARGS, NULL},
    {"arena", arena, METH_NOARGS, NULL},
    {"new_plain", new_plain, METH_O, NULL},
    {"plain_value", plain_value, METH_O, NULL},
    {"init_raw", init_raw, METH_O, NULL},
    {"init_null", init_null, METH_NOARGS, NULL},
    {"new_var", new_var, METH_O, NULL},
    {"var_items", var_items, METH_O, NULL},
    {"gc_cycle", gc_cycle, METH_NOARGS, NULL},
    {"generic_alloc", generic_alloc, METH_NOARGS, NULL},
    {"make_thing", make_thing, METH_O, NULL},
    {"take_resurrected", take_resurrected, METH_NOARGS, NULL},
    {"call_finalizer", call_finalizer, METH_O, NULL},
    {"dict_ptr", dict_ptr, METH_O, NULL},
    {"get_dict", get_dict, METH_O, NULL},
    {"set_dict", set_dict, METH_VARARGS, NULL},
    {"supports_weakrefs", supports_weakrefs, METH_O, NULL},
    {"is_gc", is_gc, METH_O, NULL},
    {"clear_weakrefs_live", clear_weakrefs_live, METH_O, NULL},
    {"gc_state", gc_state, METH_NOARGS, NULL},
    {"visit_objects", visit_objects, METH_VARARGS, NULL},
    {"tracemalloc_track", tracemalloc_track, METH_NOARGS, NULL},
    {NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT,
    .m_name = "w2_alloc",
    .m_size = -1,
    .m_methods = methods,
};

PyMODINIT_FUNC
PyInit_w2_alloc(void)
{
    GCVar_Type.tp_traverse = gcvar_traverse;
    GCVar_Type.tp_dealloc = gcvar_dealloc;
    if (PyType_Ready(&Plain_Type) < 0 || PyType_Ready(&Var_Type) < 0
        || PyType_Ready(&Thing_Type) < 0 || PyType_Ready(&GCVar_Type) < 0) {
        return NULL;
    }
    log_list = PyList_New(0);
    if (log_list == NULL) {
        return NULL;
    }
    PyObject *m = PyModule_Create(&module);
    if (m == NULL) {
        return NULL;
    }
    Managed_Type = PyType_FromSpec(&Managed_spec);
    if (Managed_Type == NULL
        || PyModule_AddObjectRef(m, "Managed", Managed_Type) < 0
        || PyModule_AddObjectRef(m, "Plain", (PyObject *)&Plain_Type) < 0
        || PyModule_AddObjectRef(m, "Var", (PyObject *)&Var_Type) < 0
        || PyModule_AddObjectRef(m, "Thing", (PyObject *)&Thing_Type) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
