// x2 shim for CPython's internal pycore_fileutils.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_FILEUTILS_H
#define X2_SHIM_PYCORE_FILEUTILS_H

#include <fcntl.h>
#include <sys/ioctl.h>
#include <sys/select.h>

// Whether select() accepts FD (CPython's definition for non-Windows platforms).
#define _PyIsSelectable_fd(FD) ((unsigned int)(FD) < (unsigned int)FD_SETSIZE)

// Sets or clears FD_CLOEXEC on FD (Python/fileutils.c's set_inheritable() with raise=1; the
// ioctl fast path); -1 with OSError on failure. ATOMIC_FLAG_WORKS is CPython's O_CLOEXEC
// cache, unused by the vendored callers (they pass NULL).
static inline int
_Py_set_inheritable(int fd, int inheritable, int *atomic_flag_works)
{
    (void)atomic_flag_works;
#if defined(FIOCLEX) && defined(FIONCLEX)
    if (ioctl(fd, inheritable ? FIONCLEX : FIOCLEX, NULL) == 0) {
        return 0;
    }
    if (errno != ENOTTY && errno != EACCES) {
        PyErr_SetFromErrno(PyExc_OSError);
        return -1;
    }
#endif
    int flags = fcntl(fd, F_GETFD);
    if (flags < 0) {
        PyErr_SetFromErrno(PyExc_OSError);
        return -1;
    }
    int new_flags = inheritable ? (flags & ~FD_CLOEXEC) : (flags | FD_CLOEXEC);
    if (new_flags != flags && fcntl(fd, F_SETFD, new_flags) < 0) {
        PyErr_SetFromErrno(PyExc_OSError);
        return -1;
    }
    return 0;
}

// open(2) with O_CLOEXEC that never raises (Python/fileutils.c's _Py_open_noraise()).
static inline int
_Py_open_noraise(const char *pathname, int flags)
{
    int fd;
    do {
        fd = open(pathname, flags | O_CLOEXEC);
    } while (fd < 0 && errno == EINTR);
    return fd;
}

#endif
