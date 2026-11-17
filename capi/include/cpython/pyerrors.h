#ifndef Py_CPYTHON_ERRORS_H
#  error "this header file must not be included directly"
#endif

/* Error objects */

/* PyException_HEAD defines the initial segment of every exception class. */
/* x2: exception state lives in the x2 exception object; every field of
   the structs below is private (CPython sizes, so C subclasses keep their
   tp_basicsize).  Use the PyException_ and PyUnicodeError_ functions. */
#define PyException_HEAD PyObject_HEAD PyObject *_x2_dict;\
             PyObject *_x2_args; PyObject *_x2_notes; PyObject *_x2_traceback;\
             PyObject *_x2_context; PyObject *_x2_cause;\
             char _x2_suppress_context;

typedef struct {
    PyException_HEAD
} PyBaseExceptionObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_msg;
    PyObject *_x2_excs;
    PyObject *_x2_excs_str;
} PyBaseExceptionGroupObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_msg;
    PyObject *_x2_filename;
    PyObject *_x2_lineno;
    PyObject *_x2_offset;
    PyObject *_x2_end_lineno;
    PyObject *_x2_end_offset;
    PyObject *_x2_text;
    PyObject *_x2_print_file_and_line;
    PyObject *_x2_metadata;
} PySyntaxErrorObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_msg;
    PyObject *_x2_name;
    PyObject *_x2_path;
    PyObject *_x2_name_from;
} PyImportErrorObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_encoding;
    PyObject *_x2_object;
    Py_ssize_t _x2_start;
    Py_ssize_t _x2_end;
    PyObject *_x2_reason;
} PyUnicodeErrorObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_code;
} PySystemExitObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_myerrno;
    PyObject *_x2_strerror;
    PyObject *_x2_filename;
    PyObject *_x2_filename2;
#ifdef MS_WINDOWS
    PyObject *_x2_winerror;
#endif
    Py_ssize_t _x2_written;   /* only for BlockingIOError, -1 otherwise */
} PyOSErrorObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_value;
} PyStopIterationObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_name;
} PyNameErrorObject;

typedef struct {
    PyException_HEAD
    PyObject *_x2_obj;
    PyObject *_x2_name;
} PyAttributeErrorObject;

/* Compatibility typedefs */
typedef PyOSErrorObject PyEnvironmentErrorObject;
#ifdef MS_WINDOWS
typedef PyOSErrorObject PyWindowsErrorObject;
#endif

/* Context manipulation (PEP 3134) */

PyAPI_FUNC(void) _PyErr_ChainExceptions1(PyObject *);

/* In exceptions.c */

PyAPI_FUNC(PyObject*) PyUnstable_Exc_PrepReraiseStar(
     PyObject *orig,
     PyObject *excs);

/* In signalmodule.c */

PyAPI_FUNC(int) PySignal_SetWakeupFd(int fd);

/* Support for adding program text to SyntaxErrors */

PyAPI_FUNC(void) PyErr_SyntaxLocationObject(
    PyObject *filename,
    int lineno,
    int col_offset);

PyAPI_FUNC(void) PyErr_RangedSyntaxLocationObject(
    PyObject *filename,
    int lineno,
    int col_offset,
    int end_lineno,
    int end_col_offset);

PyAPI_FUNC(PyObject *) PyErr_ProgramTextObject(
    PyObject *filename,
    int lineno);

PyAPI_FUNC(void) _Py_NO_RETURN _Py_FatalErrorFunc(
    const char *func,
    const char *message);

PyAPI_FUNC(void) PyErr_FormatUnraisable(const char *, ...);

PyAPI_DATA(PyObject *) PyExc_PythonFinalizationError;

#define Py_FatalError(message) _Py_FatalErrorFunc(__func__, (message))
