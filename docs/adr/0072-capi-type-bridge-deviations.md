# 0072 — C API type bridge: x2's solid base, names of spec-made types, no `tp_mro` on heap types

## Context

The type area (W3, `crates/capi/src/types/{mod,builtin,flags,mirror,ready,spec}.rs`) gives
every type C sees a `PyTypeObject` bound to an x2 `Type` (`docs/contracts/capi.md` §8).
CPython keeps one object for both roles; x2 has two, and the x2 side follows x2's own
rules for class layout and naming. Four observable differences follow.

## Decision

1. **`__base__` is x2's solid base.** `PyType_Ready` creates the x2 type with
   `typeops::new_foreign_type`, which computes `__base__` with CPython's `best_base` over the
   bases. For a static type whose `tp_bases` has several C bases, CPython keeps `tp_base` as
   the extension set it (numpy's `float64.__base__` is `numpy.floating`); x2's `__base__` is
   the base that lays out the instances (`float`). `tp_base` itself keeps the extension's
   value, so C code walking `tp_base` sees CPython's chain. `__mro__`, `__bases__` and
   `issubclass` are CPython's.
2. **Every C type is a non-heap type for x2.** x2 stores one name per class; for its
   non-heap types that is CPython's `tp_name`, from which `__name__`, `__module__`, the
   messages (`'module.Name' object has no attribute 'x'`), `__doc__` and `__text_signature__`
   (from the internal docstring) derive exactly as CPython does for both static and
   `PyType_FromSpec` types. So spec-made types are x2 non-heap types too (`__flags__` reports
   the C `tp_flags`, `Type::c_flags`, so `Py_TPFLAGS_HEAPTYPE` shows): `__module__` follows the
   dotted `tp_name` rather than a later write to the namespace's `__module__`, and their
   namespace holds the internal docstring (`T.__dict__['__doc__']` keeps the signature header;
   `T.__doc__` does not).
3. **A class whose type object reached C is never collected.** Every type object C sees has
   its `tp_mro` (numpy's `_descr_from_subtype` reads it directly). The MRO tuple contains the
   type itself, so for mirrors of Python classes and spec-made heap types the C reference
   cycle type → `tp_mro` → type keeps the class alive (cycles through C objects are not
   collected, ADR 0051); CPython's collector frees such classes.
4. **Builtin statics carry CPython's sizes, not the mirrors' sizes.** `PyLong_Type.tp_basicsize`
   and friends are CPython 3.15.2's, so C subtypes of builtins lay out their fields as on
   CPython; a mirror of a builtin object is as large as its kind needs. `Py_TPFLAGS_HAVE_VECTORCALL`
   is kept only where the mirror has the vectorcall field (`type`, `builtin_function_or_method`,
   `method_descriptor`), so `PyVectorcall_Function` on a Python function returns NULL and
   callers use `tp_call`.

5. **A `METH_COEXIST` dunder replaces the C slot for x2.** CPython keeps the C slot
   (`sq_length`) when a `METH_COEXIST` method of the same name (`__len__`) goes into the dict,
   so `len(x)` calls the slot while `x.__len__()` calls the method. x2's special-method table
   is what an MRO lookup finds, so both call the method. Tests must not rely on a COEXIST
   method that differs from its slot.
6. **(Not a deviation.)** The instance dict of a type with `tp_dictoffset > 0` is the dict in
   the C slot: x2's attribute access on the companion reads, creates and replaces it there
   through `CapiHooks::c_dict_get`/`c_dict_make`/`set_c_dict` (the offset is read per access,
   since extensions may set it after creating the type). `Py_TPFLAGS_MANAGED_DICT` types keep
   the dict in the companion; C reaches it through `PyObject_GenericGetDict`,
   `_PyObject_GetDictPtr` (a pin), `PyObject_VisitManagedDict` and `PyObject_ClearManagedDict`.

7. **C types over `object` that inherit `tp_new` get their own `__new__`.** CPython's
   `Num.__new__` for a spec type without `Py_tp_new` is `object.__new__`, whose C function
   allocates through `tp_alloc`. x2's own `object.__new__` makes x2 instances, so such a type
   whose instances are C blocks gets a `__new__` wrapper of the inherited C `object_new` in its
   namespace (`'__new__' in Num.__dict__` is true; calls behave as on CPython).

8. **A `tp_new` assigned after `PyType_Ready` is followed through `__new__`.** CPython's
   `type_call` calls `tp->tp_new` directly; x2 resolves `__new__` on the MRO. The `__new__`
   builtin calls its class's `tp_new` as read at call time (CPython's `tp_new_wrapper` does
   the same), and `PyType_Modified` gives an extension type whose `tp_new` differs from the
   one its inherited `__new__` calls a `__new__` of its own (numpy's
   `PyArrayInitDTypeMeta_FromSpec`; `'__new__' in T.__dict__` becomes true). A type that
   inherits `__new__` and changes `tp_new` without calling `PyType_Modified` keeps calling
   the inherited function.

## Consequences

numpy's scalar hierarchy readies and creates instances with the right layout; Python code
printing `float64.__base__` sees `float` (CPython: `numpy.floating`). Messages naming
spec-made types use their `__name__`. Extensions that require `tp_mro` on heap types must
use `PyType_GetBaseByToken`/`PyType_IsSubtype` instead (the documented API).
