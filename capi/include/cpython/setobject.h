#ifndef Py_CPYTHON_SETOBJECT_H
#  error "this header file must not be included directly"
#endif

/* There are three kinds of entries in the table:

1. Unused:  key == NULL and hash == 0
2. Dummy:   key == dummy and hash == -1
3. Active:  key != NULL and key != dummy and hash != -1

The hash field of Unused slots is always zero.

The hash field of Dummy slots are set to -1
meaning that dummy entries can be detected by
either entry->key==dummy or by entry->hash==-1.
*/

#define PySet_MINSIZE 8

typedef struct {
    PyObject *key;
    Py_hash_t hash;             /* Cached hash code of the key */
} setentry;

/* The SetObject data structure is shared by set and frozenset objects.

Invariant for sets:
 - hash is -1

Invariants for frozensets:
 - data is immutable.
 - hash is the hash of the frozenset or -1 if not computed yet.

*/

/* x2: the table lives in the x2 set; fields private (CPython sizes). */
typedef struct {
    PyObject_HEAD
    Py_ssize_t _x2_fill;
    Py_ssize_t _x2_used;
    Py_ssize_t _x2_mask;
    setentry *_x2_table;
    Py_hash_t _x2_hash;
    Py_ssize_t _x2_finger;
    setentry _x2_smalltable[PySet_MINSIZE];
    PyObject *_x2_weakreflist;
} PySetObject;

#define _PySet_CAST(so) \
    (assert(PyAnySet_Check(so)), _Py_CAST(PySetObject*, so))

static inline Py_ssize_t PySet_GET_SIZE(PyObject *so) {
    assert(PyAnySet_Check(so));
    return PySet_Size(so);
}
#define PySet_GET_SIZE(so) PySet_GET_SIZE(_PyObject_CAST(so))
