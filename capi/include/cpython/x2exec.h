/* x2: execution contexts (ADR 0179), x2-specific; no CPython counterpart.

   A PyX2Exec is one Python execution that C code suspends and resumes on the
   calling thread while it moves the native stack itself (greenlet's
   slp_switch).  The executions of a thread share its PyThreadState; each one
   has its own frames, handled exceptions and contextvars context.  The
   thread's own execution is no context: an idle context takes it over as the
   save side of a switch.  Everything but PyX2Exec_New and
   PyX2Exec_SetStackCopy needs the GIL. */

#ifndef Py_LIMITED_API
#ifndef Py_X2EXEC_H
#define Py_X2EXEC_H
#ifdef __cplusplus
extern "C" {
#endif

typedef struct _PyX2Exec PyX2Exec;

/* A new idle context: no execution, no value stack yet.  Never NULL. */
PyAPI_FUNC(PyX2Exec *) PyX2Exec_New(void);

/* Frees ctx (NULL is ignored), dropping a suspended execution it holds
   without unwinding.  Freeing the running context is a fatal error. */
PyAPI_FUNC(void) PyX2Exec_Free(PyX2Exec *ctx);

/* Suspends the running execution into save_into and resumes restore_from's,
   or starts a new execution on restore_from when it is idle.  save_into is
   the running context, an idle context while the thread's own execution
   runs, or NULL to end the running context's execution (every frame of it
   returned) and free that context.  0 on success, -1 with an exception and
   nothing changed.  The caller moves the native stack next and calls no
   Python API in between. */
PyAPI_FUNC(int) PyX2Exec_Switch(PyX2Exec *save_into, PyX2Exec *restore_from);

/* Registers copy, the len bytes (len 0: none) spilled from the native stack
   at origin for ctx's suspended execution, replacing the previous one.  While
   ctx is suspended, collections scan conservatively the part spilled from at
   or above the execution's innermost interpreter floor.  The memory stays
   allocated until replaced here or ctx is freed.  NULL ctx is ignored. */
PyAPI_FUNC(void) PyX2Exec_SetStackCopy(PyX2Exec *ctx, const void *origin,
                                        const void *copy, size_t len);

/* The frame object of the innermost frame of the execution ctx holds
   suspended (new reference): None when it holds none or runs no frame; NULL
   with an exception on failure. */
PyAPI_FUNC(PyObject *) PyX2Exec_GetFrame(PyX2Exec *ctx);

/* The contextvars.Context of the execution ctx holds suspended, or of the
   running execution when ctx is NULL: 1 with *context a new reference, 0 with
   *context NULL when it has none yet, -1 with an exception. */
PyAPI_FUNC(int) PyX2Exec_GetContext(PyX2Exec *ctx, PyObject **context);

/* Makes context (a contextvars.Context, or NULL for none) the context of the
   execution ctx holds suspended, or of the running execution when ctx is
   NULL.  0 on success, -1 with an exception. */
PyAPI_FUNC(int) PyX2Exec_SetContext(PyX2Exec *ctx, PyObject *context);

#ifdef __cplusplus
}
#endif
#endif /* !Py_X2EXEC_H */
#endif /* !Py_LIMITED_API */
