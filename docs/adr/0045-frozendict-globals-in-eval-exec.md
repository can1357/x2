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
then give the code a private `dict` copy of the frozendict as its globals and keep the
frozendict as the default locals mapping. Reads, module-level stores (which fail through the
locals mapping exactly as in CPython), `__builtins__` lookup and functions defined by the code
all behave as CPython's.

## Consequences

Deviations from CPython, all needing code that writes through `global` or inspects the globals
object: a `global` store reached at run time succeeds in the private copy instead of raising
`TypeError: frozendict object does not support item assignment`; `globals()` inside the code
returns the copy, not the frozendict. A frozendict passed as explicit locals is unaffected
(x2 already runs code with any mapping as locals), except that a failing `del` of a name
reports the mapping's `TypeError` where CPython reports `NameError` (a pre-existing difference
of `DELETE_NAME` with non-dict locals).
