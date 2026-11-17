# 0045 — `frozendict` globals in `eval`/`exec`

## Context

CPython 3.15 accepts a `frozendict` as the globals of `eval` and `exec`. Without a
`__builtins__` key it raises `TypeError: cannot assign __builtins__ to frozendict globals`;
with one, the code runs read-only: module-level stores, deletes, imports and definitions go
to the (default) locals mapping, the frozendict itself, and fail (`'frozendict' object does
not support item assignment`; `del` reports `NameError`), and `global` stores fail with
`frozendict object does not support item assignment`. x2's frames and functions require a
`dict` for their globals (every global load, store and inline cache relies on it).

## Decision

`eval`/`exec` (`crates/builtins/src/scope.rs`) check for `__builtins__` with CPython's error,
then run the code with the frozendict itself as its globals and, by default, its locals
mapping. A `FrozenDict` embeds its `Dict` table at offset zero, so global and name lookups
read that table (`objects::dict::frozen_storage`); `LOAD_GLOBAL`'s inline fast path and caches
see a non-`dict` value and take the generic lookup. `STORE_GLOBAL` and `DELETE_GLOBAL` raise
CPython's `TypeError: frozendict object does not support item assignment` / `deletion` when
the function's globals are not a `dict`; module-level stores, definitions and imports fail
through the frozendict locals mapping exactly as in CPython; `DELETE_NAME` reports any
failure of the mapping's delete as `NameError`, as CPython's does. `globals()`, `f_globals`
and functions made by the code hold the frozendict.

## Consequences

No known deviation from CPython 3.15.2 (`corpus/t2/py315_classes/frozendict_exec_globals.py`).
Code under frozendict globals never specialises `LOAD_GLOBAL` (CPython's frozendict globals
are a rare, read-only configuration).
