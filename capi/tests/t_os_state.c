/* C code in a subinterpreter with _x2.private_os_state sees the interpreter's working
   directory and environment: relative paths through the C library, getcwd, and the
   environment functions (ADR 0208). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

/* write_read(name, text): writes `text` to the relative file `name` with fopen and reads it
   back. */
static PyObject *
write_read(PyObject *module, PyObject *args)
{
    const char *name, *text;
    if (!PyArg_ParseTuple(args, "ss", &name, &text)) {
        return NULL;
    }
    FILE *file = fopen(name, "w");
    if (file == NULL) {
        return PyErr_SetFromErrnoWithFilename(PyExc_OSError, name);
    }
    fputs(text, file);
    fclose(file);
    file = fopen(name, "r");
    if (file == NULL) {
        return PyErr_SetFromErrnoWithFilename(PyExc_OSError, name);
    }
    char buffer[256];
    size_t length = fread(buffer, 1, sizeof buffer, file);
    fclose(file);
    return PyUnicode_FromStringAndSize(buffer, (Py_ssize_t)length);
}

/* cwd(): the C library's getcwd. */
static PyObject *
cwd(PyObject *module, PyObject *unused)
{
    char buffer[4096];
    if (getcwd(buffer, sizeof buffer) == NULL) {
        return PyErr_SetFromErrno(PyExc_OSError);
    }
    return PyUnicode_FromString(buffer);
}

/* c_getenv(name): the C library's getenv, None when unset. */
static PyObject *
c_getenv(PyObject *module, PyObject *args)
{
    const char *name;
    if (!PyArg_ParseTuple(args, "s", &name)) {
        return NULL;
    }
    const char *value = getenv(name);
    if (value == NULL) {
        Py_RETURN_NONE;
    }
    return PyUnicode_FromString(value);
}

/* c_setenv(name, value, overwrite=1). */
static PyObject *
c_setenv(PyObject *module, PyObject *args)
{
    const char *name, *value;
    int overwrite = 1;
    if (!PyArg_ParseTuple(args, "ss|i", &name, &value, &overwrite)) {
        return NULL;
    }
    if (setenv(name, value, overwrite) != 0) {
        return PyErr_SetFromErrno(PyExc_OSError);
    }
    Py_RETURN_NONE;
}

/* c_unsetenv(name). */
static PyObject *
c_unsetenv(PyObject *module, PyObject *args)
{
    const char *name;
    if (!PyArg_ParseTuple(args, "s", &name)) {
        return NULL;
    }
    if (unsetenv(name) != 0) {
        return PyErr_SetFromErrno(PyExc_OSError);
    }
    Py_RETURN_NONE;
}

/* c_putenv("NAME=VALUE"): putenv keeps the string, so it is allocated and never freed. */
static PyObject *
c_putenv(PyObject *module, PyObject *args)
{
    const char *text;
    if (!PyArg_ParseTuple(args, "s", &text)) {
        return NULL;
    }
    char *kept = strdup(text);
    if (kept == NULL) {
        return PyErr_NoMemory();
    }
    if (putenv(kept) != 0) {
        return PyErr_SetFromErrno(PyExc_OSError);
    }
    Py_RETURN_NONE;
}

/* read_nogil(name, sleep_ms): with the GIL released, sleeps, then opens the relative file
   `name` and reads it, while other interpreters' threads run. */
static PyObject *
read_nogil(PyObject *module, PyObject *args)
{
    const char *name;
    int sleep_ms = 1;
    if (!PyArg_ParseTuple(args, "s|i", &name, &sleep_ms)) {
        return NULL;
    }
    char buffer[256];
    ssize_t length = -1;
    int error = 0;
    struct timespec pause;
    pause.tv_sec = 0;
    pause.tv_nsec = (long)sleep_ms * 1000000L;

    Py_BEGIN_ALLOW_THREADS
    nanosleep(&pause, NULL);
    int fd = open(name, O_RDONLY);
    if (fd < 0) {
        error = errno;
    }
    else {
        length = read(fd, buffer, sizeof buffer);
        if (length < 0) {
            error = errno;
        }
        close(fd);
    }
    Py_END_ALLOW_THREADS

    if (error != 0) {
        errno = error;
        return PyErr_SetFromErrnoWithFilename(PyExc_OSError, name);
    }
    return PyBytes_FromStringAndSize(buffer, length);
}

static PyMethodDef methods[] = {
    {"write_read", write_read, METH_VARARGS, NULL},
    {"cwd", cwd, METH_NOARGS, NULL},
    {"getenv", c_getenv, METH_VARARGS, NULL},
    {"setenv", c_setenv, METH_VARARGS, NULL},
    {"unsetenv", c_unsetenv, METH_VARARGS, NULL},
    {"putenv", c_putenv, METH_VARARGS, NULL},
    {"read_nogil", read_nogil, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyModuleDef_Slot slots[] = {
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_os_state",
    .m_size = 0,
    .m_methods = methods,
    .m_slots = slots,
};

PyMODINIT_FUNC
PyInit_t_os_state(void)
{
    return PyModuleDef_Init(&module_def);
}
