/* Cell object interface */

#ifndef Py_LIMITED_API
#ifndef Py_CELLOBJECT_H
#define Py_CELLOBJECT_H
#ifdef __cplusplus
extern "C" {
#endif

/* x2: the content lives in the x2 cell; field private. */
typedef struct {
    PyObject_HEAD
    PyObject *_x2_ref;
} PyCellObject;

/* PyCell_GET (borrowed, NULL when empty) and PyCell_SET: the cell takes over
   the caller's reference to value, and the reference it held to the previous
   content passes to the caller, as with CPython's field store. */
PyAPI_FUNC(PyObject *) _PyX2_CellGet(PyObject *op);
PyAPI_FUNC(void) _PyX2_CellSet(PyObject *op, PyObject *value);

PyAPI_DATA(PyTypeObject) PyCell_Type;

#define PyCell_Check(op) Py_IS_TYPE((op), &PyCell_Type)

PyAPI_FUNC(PyObject *) PyCell_New(PyObject *);
PyAPI_FUNC(PyObject *) PyCell_Get(PyObject *);
PyAPI_FUNC(int) PyCell_Set(PyObject *, PyObject *);

static inline PyObject* PyCell_GET(PyObject *op) {
    assert(PyCell_Check(op));
    return _PyX2_CellGet(op);
}
#define PyCell_GET(op) PyCell_GET(_PyObject_CAST(op))

static inline void PyCell_SET(PyObject *op, PyObject *value) {
    assert(PyCell_Check(op));
    _PyX2_CellSet(op, value);
}
#define PyCell_SET(op, value) PyCell_SET(_PyObject_CAST(op), (value))

#ifdef __cplusplus
}
#endif
#endif /* !Py_TUPLEOBJECT_H */
#endif /* Py_LIMITED_API */
