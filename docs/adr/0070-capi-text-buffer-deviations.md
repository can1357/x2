# 0070 — C API text and buffers: fresh-string mutation, capsule finalizers, deferred C releases

## Context

The text and buffer API (area W12, `crates/capi/src/{unicode,codecs,bytes,bytearray,buffer,
memoryview,capsule}.rs`) keeps every str, bytes and bytearray in its x2 object; C reads and
writes the x2 payload through `PyUnicode_DATA`/`PyBytes_AS_STRING` (`_PyX2_*` helpers).
Several CPython behaviours rely on C owning the object outright:

1. `PyUnicode_New` + `PyUnicode_WriteChar`/`Fill`/`CopyCharacters` mutate a string that must
   not be shared. CPython's test is `unicode_modifiable`: refcount 1, no cached hash, not
   interned, exact str.
2. A capsule's destructor runs when its last reference goes, with the capsule still valid
   (destructors call `PyCapsule_GetPointer` on it).
3. A C exporter's `bf_releasebuffer` runs when the consumer releases the view.
4. `PyUnicode_CHECK_INTERNED` distinguishes mortal (1) and immortal (2) interned strings;
   `PyUnicode_IS_COMPACT` is 0 for legacy strings.

## Decision

1. Strings and bytes are never C-primary: `PyUnicode_New(n, maxchar)` and
   `PyBytes_FromStringAndSize(NULL, n)` allocate the x2 object at once with a zeroed payload
   of CPython's width, and C writes into it. A string is modifiable when its C reference
   count is 1, its hash is not cached, it is not interned and it is an exact str (ADR 0050:
   x2 cannot see Python references, so a string Python code also holds passes the test when
   C holds exactly one reference, the same caveat as `PySet_Add`).
2. A capsule is an x2 object of the native type `PyCapsule`; its destructor runs from the
   type's `__del__` finalizer, inside a call scope, after the capsule becomes unreachable
   (the ADR 0051 timing). `PyCapsule.__dict__` therefore also lists `__del__`.
3. An x2 consumer of a C exporter holds a `BufferExport` whose lease queues the C
   `Py_buffer` when the export ends; `bf_releasebuffer` and the release of `view->obj` run at
   the next safe point (the next `CallScope::enter` or `gc_hooks::service`), never inside
   x2's buffer machinery. The export ends when every memoryview sharing it (the view and the
   views derived from it by `cast` or slicing) is released or collected; CPython frees an
   unreleased temporary derived view at once by reference counting, x2 at the next
   collection, so `memoryview(c_obj).cast("B").tolist()` keeps the C export until then.
4. Every string is compact (`PyUnicode_IS_COMPACT` is 1); `PyUnicode_CHECK_INTERNED` returns
   2 for interned strings whose C object is immortal and 1 otherwise.
5. `PyUnicodeWriter_WriteUCS4` rejects code points above U+10FFFF with CPython's
   `character must be in range(0x110000)` instead of building an invalid string.
6. The MBCS/code-page functions (`PyUnicode_DecodeMBCS`, `PyUnicode_EncodeCodePage`, …) are
   Windows-only in CPython and are not exported.

## Consequences

The documented CPython patterns (fill a fresh string or bytes object, then return it; a
capsule destructor reading its capsule; get/release buffer pairs) behave as in CPython. Code
that relies on the exact moment a capsule destructor or a C `bf_releasebuffer` runs observes
it later, at the next safe point; code that needs the C export released at a known point
releases its derived views explicitly (`with view.cast("B") as flat:`), which behaves the
same on both interpreters.
