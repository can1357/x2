# 0178 — Spec types over a base whose metaclass has its own `tp_new` are instances of `type`

## Context

`PyType_FromMetaclass` and the functions built on it (`PyType_FromSpec`,
`PyType_FromSpecWithBases`, `PyType_FromModuleAndSpec`, `PyType_FromSlots`) derive the
metaclass from the requested one (`type` when NULL) and the bases' metaclasses. CPython 3.12 and
3.13 accepted a derived metaclass with a custom `tp_new` from the non-`Metaclass` entry points
with a `DeprecationWarning` (without calling that `tp_new`); CPython 3.14 and 3.15 raise
`TypeError: Metaclasses with custom tp_new are not supported.` from every entry point (checked
against the 3.15.2 oracle: `capi/tests/t_specmeta.c`).

x2's `pyconfig.h` selects Cython's limited-API mode for every Cython module (`capi/README.md`
"Cython"), so every `cdef class` is made by `PyType_FromModuleAndSpec(module, spec, bases)`.
Cython passes all declared bases: pyarrow 26's `cdef class KeyValueMetadata(_Metadata, Mapping)`
passes `(_Metadata, collections.abc.Mapping)`, whose derived metaclass is `abc.ABCMeta` (a
Python `__new__`), and `import pyarrow` fails. CPython builds of pyarrow do not use that path:
Cython makes a static type with `tp_bases = (_Metadata, Mapping)`, and `PyType_Ready` never
derives a metaclass, so `type(pa.KeyValueMetadata) is type`. The same pyx under Cython's
limited API fails on CPython 3.15 too; no CPython build ever produces the
`abc.ABCMeta`-instance class.

## Decision

When no metaclass is requested (NULL argument and no `Py_tp_metaclass` slot) and the derived
metaclass's `tp_new` is not `type`'s, x2 creates the type as an instance of `type` instead of
raising (`crates/capi/src/types/spec.rs`, `from_slots_or_spec`). A requested metaclass with its
own `tp_new` is still refused, as CPython. The bases, MRO, layout and slots are unchanged, so
the class behaves as the static type of a CPython build of the same Cython code: `Mapping`'s
mixin methods are inherited, `isinstance(kv, Mapping)` holds through the MRO, and Python
subclasses that also list an ABC get `ABCMeta` from their own bases.

Not chosen: CPython 3.13's behaviour (an `ABCMeta` instance created without `ABCMeta.__new__`).
Such a class has no `_abc_impl` of its own and shares `Mapping`'s registry and caches through
attribute lookup, so `isinstance({}, KeyValueMetadata)` would be true once `dict` is cached as a
`Mapping`.

## Consequences

C code that relies on the `TypeError` for an unrequested custom-`tp_new` metaclass gets a type
instead under x2; the deviation is covered by `capi/tests/run_t_specmeta_x2.py` (x2 only),
while `run_t_specmeta.py` keeps the shared behaviour compared with the oracle.
