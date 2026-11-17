// x2 shim for CPython's internal pycore_pyhash.h (ADR 0082): the expat member of the hash
// secret, which salts expat's hash tables.
#ifndef X2_SHIM_PYCORE_PYHASH_H
#define X2_SHIM_PYCORE_PYHASH_H

#include <stdint.h>
#include <unistd.h>
#if defined(__APPLE__)
#  include <sys/random.h>
#endif

typedef struct {
    struct {
        uint8_t hashsalt16[16];
        Py_hash_t hashsalt;
    } expat;
} _x2_HashSecret_t;

// The salt, drawn from the system's entropy source on first use (per translation unit).
static inline _x2_HashSecret_t *
_x2_hash_secret(void)
{
    static _x2_HashSecret_t secret;
    static int ready;
    if (!ready) {
        if (getentropy(&secret, sizeof(secret)) != 0) {
            memset(&secret, 0, sizeof(secret));
        }
        ready = 1;
    }
    return &secret;
}

#define _Py_HashSecret (*_x2_hash_secret())

#endif
