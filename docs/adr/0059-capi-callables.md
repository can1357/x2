# 0059 — C API callables: message attribution, synthesized method definitions, static docs

## Context

The callables area (W5, `crates/capi/src/{cfunction,descr,call}.rs`) runs every C function of
a `PyMethodDef`, `PyGetSetDef` and `PyMemberDef` through one shared body per kind
(`NativeFn::Foreign`, `MethodKind::ForeignGetSet`, contract §8). That body receives the
definition and the receiver, not the Python object that was called. CPython's C structs
also expose definitions C code may read or write after the function exists, and its function
objects carry a vectorcall pointer and watcher callbacks x2's interpreter has no use for.

## Decision

1. **Message attribution.** Argument errors and `_Py_CheckFunctionResult` messages are
   worded from the definition and the receiver: a module function or a function without
   `self` is `<built-in function f>` / `module.f()`; an instance method is its method
   descriptor (`<method 'f' of 'mod.T' objects>`, `T.f()`), which is what CPython names for
   the usual `obj.f()` call (`LOAD_ATTR` method form); a class method is the builtin bound
   to the class. A bound C method stored first (`m = obj.f; m()`) is named like the
   descriptor too, where CPython names `<built-in method f of T object at 0x…>`; a
   `METH_VARARGS` bound method called with keywords says `T.f() takes no keyword
   arguments` where CPython's `cfunction_call` says `f()`. A NULL returned without an
   exception through `PyObject_Call` is reported with the inner function's name (CPython's
   keyword-free `_PyVectorcall_Call` does not check, so the outer caller is named).
2. **Builtins implemented by x2** (`len`, `list.append`, …) have no C body. The mirror of
   such a builtin or method descriptor points `m_ml`/`d_method` at a synthesized
   `PyMethodDef` with the name, `METH_VARARGS | METH_KEYWORDS` and an entry that raises
   `SystemError`, so C fast paths that call `ml_meth` directly for `METH_O`/`METH_NOARGS`
   (Cython's) fall back to the call protocol. `PyCFunction_GetFlags(len)` is therefore 3,
   not 8. Mirrors of x2 getset and member descriptors point at synthesized definitions
   with only the name (`get`/`set` NULL; members `_Py_T_NONE`, `Py_READONLY`).
3. **Docstrings of x2 builtins.** C-made definitions read their docstring from the C
   definition at every `__doc__` access (the objects runtime's foreign-doc hook), so numpy's
   `add_docstring` writes to `ml_doc`/`d_getset->doc`/`d_member->doc` show, as in CPython.
   The synthesized definitions behind x2's own builtins (item 2) are copies: a C write to
   their `ml_doc` or `doc` does not change the builtin's `__doc__`.
4. **Function objects.** `PyFunction_SetVectorcall` makes the function run a trampoline
   (`vm::code::new_vectorcall_trampoline`: `def _(*args, **kwargs)` passing both to a native
   that calls the C entry with the function as callable) while `__code__` keeps showing the
   function's code (`Function::shown_code`); every call path, the JIT's included, reaches the
   C entry, `PyVectorcall_Function` reports it, assigning `__code__` or `__defaults__` keeps it
   (as CPython), and setting the entry `PyVectorcall_Function` gives for plain functions
   restores interpretation. Deviation: a traceback through such a call shows one frame for the
   function (at its `def` line) where CPython shows none.
   `PyFunction_AddWatcher`/`ClearWatcher` use CPython's eight ids and messages; while any
   watcher is registered the vm calls the dispatcher (`VmThread::set_function_watch_hook`):
   `CREATE` at creation (before `MAKE_FUNCTION` stores defaults or closure, as CPython),
   `MODIFY_CODE`/`MODIFY_DEFAULTS`/`MODIFY_KWDEFAULTS`/`MODIFY_QUALNAME` before the setters
   (Python attributes and `PyFunction_Set*`; `None` is reported as NULL), `DESTROY` when the
   finalizer queue sees the function dead (every function is registered for finalization while
   watchers exist, so `DESTROY` comes one collection after death). A failing callback is
   reported as unraisable with CPython's message; the other watchers still run.
5. **`PyWrapper_New`** checks that `self` is an instance of the descriptor's owner (x2's
   `method-wrapper` cannot hold a foreign receiver); CPython 3.15 does not check.
6. **`m_module`** of `PyCFunction_NewEx(ml, self, module)`/`PyCMethod_New` is the function's
   `__module__` (`objects::descr::set_native_module`; NULL stores `None`), as in CPython. The
   argument-error wording of a C function still takes the module part from a bound module's
   `__name__`, so `PyCFunction_NewEx(ml, NULL, "m")` says `f()` where CPython says `m.f()`.

## Consequences

Programs that print these messages for the common call forms match CPython byte for byte
(the `capi/tests/callables*.c` matrix); the listed forms differ only in the named callable.
Each distinct C definition costs one leaked `MethodDef` for the process (deduplicated by
address and contents), as the objects API stores `&'static MethodDef`.
